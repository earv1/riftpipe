//! Browser (WASM/OPFS) auto-capture shell built on [`riftpipe_core::sync::capture`].
//!
//! Hooks local user-facing OPFS mutations in [`crate::storage::file`] (`writeFile`,
//! `writeFileBytes`, `deleteFile`) and emits generic `file.*` / `record.*` events
//! through [`crate::storage::events`]'s single-tab writer queue.
//!
//! **Golden Rule:** Remote CRDT merges and peer deletes (`opfs_on_merged` /
//! `opfs::queue_merged_file` / `opfs::queue_removed_file`) MUST NEVER route
//! through this module. Only local mutations authored by this device are captured.

use std::cell::RefCell;

use riftpipe_core::sync::capture::{
    parse_context_json, CaptureAction, CaptureCoalescer, CaptureConfig, CapturedEvent,
};
use wasm_bindgen::prelude::*;

/// Current wall-clock timestamp in whole milliseconds (`Date.now()`).
fn now_ms() -> u64 {
    js_sys::Date::now().max(0.0) as u64
}

/// Format a 32-byte board topic as a lowercase 64-char hex scope identifier.
pub(crate) fn scope_hex(topic: &[u8; 32]) -> String {
    topic.iter().map(|b| format!("{b:02x}")).collect()
}

/// Decode a 64-char hex scope identifier back into a 32-byte board topic.
pub(crate) fn parse_scope_hex(scope: &str) -> Option<[u8; 32]> {
    if scope.len() != 64 || !scope.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&scope[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Pure, browser-independent capture shell state (unit-testable without DOM/OPFS).
#[derive(Debug, Default)]
pub(crate) struct CaptureRuntime {
    config: CaptureConfig,
    coalescer: CaptureCoalescer,
    timer_gen: u64,
    armed_due_ms: Option<u64>,
}

impl CaptureRuntime {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Replace the active [`CaptureConfig`] from JSON. An empty `rules` list disables capture.
    pub(crate) fn configure_json(&mut self, config_json: &str) -> Result<(), String> {
        let config: CaptureConfig = serde_json::from_str(config_json)
            .map_err(|e| format!("invalid auto-capture config JSON: {e}"))?;
        self.config = config;
        Ok(())
    }

    /// Replace the per-writer provenance context map from a JSON object string.
    pub(crate) fn set_context_json(&mut self, context_json: &str) -> Result<(), String> {
        let ctx = parse_context_json(context_json)
            .ok_or_else(|| "capture context must be a JSON object".to_string())?;
        self.config.context = ctx;
        Ok(())
    }

    /// Whether capture is enabled and `rel_path` matches a non-`Off` rule.
    pub(crate) fn should_capture(&self, rel_path: &str) -> bool {
        !self.config.rules.is_empty() && self.config.match_rule(rel_path).is_some()
    }

    pub(crate) fn begin_batch(&mut self, scope: &str) -> String {
        self.coalescer.begin_batch(scope)
    }

    pub(crate) fn end_batch(&mut self, scope: &str, token: &str) -> Vec<CapturedEvent> {
        self.coalescer.end_batch(scope, token)
    }

    pub(crate) fn record_write(
        &mut self,
        scope: &str,
        rel_path: &str,
        before: Option<&[u8]>,
        after: &[u8],
        now_ms: u64,
    ) -> CaptureAction {
        self.coalescer
            .record_write(&self.config, scope, "", rel_path, before, after, now_ms)
    }

    pub(crate) fn record_delete(
        &mut self,
        scope: &str,
        rel_path: &str,
        before: Option<&[u8]>,
        now_ms: u64,
    ) -> CaptureAction {
        self.coalescer
            .record_delete(&self.config, scope, "", rel_path, before, now_ms)
    }

    /// Decide whether a new settle timer should be armed for `scope`.
    /// Returns `Some((generation, delay_ms))` when a timer should be spawned.
    pub(crate) fn plan_timer(&mut self, scope: &str, now_ms: u64) -> Option<(u64, u64)> {
        let earliest = self.coalescer.next_due_ms(scope)?;
        if self.armed_due_ms.is_some_and(|armed| armed <= earliest) {
            return None;
        }
        self.timer_gen = self.timer_gen.wrapping_add(1);
        self.armed_due_ms = Some(earliest);
        Some((self.timer_gen, earliest.saturating_sub(now_ms)))
    }

    /// Handle a timer wake for `expected_gen`. Returns `None` if this timer was
    /// superseded by a newer timer or board switch; otherwise returns due events
    /// and an optional follow-up `(next_gen, next_delay_ms)` timer to arm.
    pub(crate) fn on_timer_fire(
        &mut self,
        expected_gen: u64,
        active_scope: &str,
        now_ms: u64,
    ) -> Option<TimerOutcome> {
        if self.timer_gen != expected_gen {
            return None;
        }
        self.armed_due_ms = None;
        let events = self.coalescer.poll_due(active_scope, now_ms);
        let next_timer = self.plan_timer(active_scope, now_ms);
        Some(TimerOutcome { events, next_timer })
    }

    /// Flush all pending unsettled entries for `scope` and cancel any armed timer.
    pub(crate) fn flush_scope(&mut self, scope: &str) -> Vec<CapturedEvent> {
        self.timer_gen = self.timer_gen.wrapping_add(1);
        self.armed_due_ms = None;
        self.coalescer.flush_scope(scope)
    }

    /// Flush all pending unsettled entries for an inactive `scope` without
    /// disturbing the currently active board's settle timer.
    pub(crate) fn flush_inactive_scope(&mut self, scope: &str) -> Vec<CapturedEvent> {
        self.coalescer.flush_scope(scope)
    }

    /// Flush `prev_scope` (if `Some`), or any pending other scopes already in the coalescer
    /// (when `prev_scope` is `None`), including any buffered events in open batches. Drops all
    /// pending entries/batches outside `new_scope`, and invalidates any armed timer when a
    /// switch/flush occurred so pending entries never leak across boards.
    pub(crate) fn switch_scope(
        &mut self,
        prev_scope: Option<&str>,
        new_scope: &str,
    ) -> Vec<(String, Vec<CapturedEvent>)> {
        let mut flushed = Vec::new();
        match prev_scope {
            Some(prev) => {
                self.timer_gen = self.timer_gen.wrapping_add(1);
                self.armed_due_ms = None;
                let mut events = self.coalescer.drain_batches(prev);
                events.extend(self.coalescer.flush_scope(prev));
                if !events.is_empty() {
                    flushed.push((prev.to_string(), events));
                }
            }
            None => {
                let other_scopes: Vec<String> = self
                    .coalescer
                    .pending_scopes()
                    .into_iter()
                    .filter(|scope| scope != new_scope)
                    .collect();
                if !other_scopes.is_empty() {
                    self.timer_gen = self.timer_gen.wrapping_add(1);
                    self.armed_due_ms = None;
                    for scope in other_scopes {
                        let mut events = self.coalescer.drain_batches(&scope);
                        events.extend(self.coalescer.flush_scope(&scope));
                        if !events.is_empty() {
                            flushed.push((scope, events));
                        }
                    }
                }
            }
        }
        self.coalescer.drop_other_scopes(new_scope);
        flushed
    }
}

/// Outcome of a non-stale settle timer firing.
pub(crate) struct TimerOutcome {
    pub(crate) events: Vec<CapturedEvent>,
    pub(crate) next_timer: Option<(u64, u64)>,
}

thread_local! {
    static RUNTIME: RefCell<CaptureRuntime> = RefCell::new(CaptureRuntime::new());
}

fn event_data_value(ev: &CapturedEvent) -> serde_json::Value {
    serde_json::from_str(&ev.data_json()).unwrap_or(serde_json::Value::Null)
}

async fn emit_events_on_board(board: [u8; 32], events: Vec<CapturedEvent>) {
    for ev in events {
        let data = event_data_value(&ev);
        crate::storage::events::append_on_board(board, &ev.log_dir, ev.kind, data).await;
    }
}

fn arm_timer(gen: u64, delay_ms: u64) {
    let wait = delay_ms.min(u32::MAX as u64) as u32;
    wasm_bindgen_futures::spawn_local(async move {
        gloo_timers::future::TimeoutFuture::new(wait).await;
        let board = crate::storage::opfs::active_board();
        let scope = scope_hex(&board);
        let now = now_ms();
        let outcome = RUNTIME.with(|rt| rt.borrow_mut().on_timer_fire(gen, &scope, now));
        if let Some(TimerOutcome { events, next_timer }) = outcome {
            if let Some((next_gen, next_delay)) = next_timer {
                arm_timer(next_gen, next_delay);
            }
            emit_events_on_board(board, events).await;
        }
    });
}

/// Whether local auto-capture is enabled and `rel_path` matches a non-`Off` rule.
/// Used by [`crate::storage::file`] to avoid pre-write OPFS snapshot reads when
/// capture is disabled or the path is excluded/unmatched.
pub(crate) fn should_capture(rel_path: &str) -> bool {
    RUNTIME.with(|rt| rt.borrow().should_capture(rel_path))
}

fn apply_action(
    rt: &mut CaptureRuntime,
    scope: &str,
    now: u64,
    active: bool,
    action: CaptureAction,
) -> (Vec<CapturedEvent>, Option<(u64, u64)>) {
    match action {
        CaptureAction::None => (Vec::new(), None),
        CaptureAction::EmitNow(ev) => (vec![ev], None),
        CaptureAction::ScheduleWake(_) if active => (Vec::new(), rt.plan_timer(scope, now)),
        CaptureAction::ScheduleWake(_) => (rt.flush_inactive_scope(scope), None),
    }
}

/// Record a completed local OPFS write (`before` = `None` when the file did not exist).
pub(crate) async fn after_write(
    board: [u8; 32],
    rel_path: &str,
    before: Option<&[u8]>,
    after: &[u8],
) {
    let scope = scope_hex(&board);
    let now = now_ms();
    let active = crate::storage::opfs::active_board() == board;
    let (emit_now, timer) = RUNTIME.with(|rt| {
        let mut rt = rt.borrow_mut();
        let action = rt.record_write(&scope, rel_path, before, after, now);
        apply_action(&mut rt, &scope, now, active, action)
    });
    if let Some((gen, delay_ms)) = timer {
        arm_timer(gen, delay_ms);
    }
    if !emit_now.is_empty() {
        emit_events_on_board(board, emit_now).await;
    }
}

/// Record a completed local OPFS file delete.
pub(crate) async fn after_delete(board: [u8; 32], rel_path: &str, before: Option<&[u8]>) {
    let scope = scope_hex(&board);
    let now = now_ms();
    let active = crate::storage::opfs::active_board() == board;
    let (emit_now, timer) = RUNTIME.with(|rt| {
        let mut rt = rt.borrow_mut();
        let action = rt.record_delete(&scope, rel_path, before, now);
        apply_action(&mut rt, &scope, now, active, action)
    });
    if let Some((gen, delay_ms)) = timer {
        arm_timer(gen, delay_ms);
    }
    if !emit_now.is_empty() {
        emit_events_on_board(board, emit_now).await;
    }
}

/// Called by [`crate::storage::opfs::set_active_board`] whenever the active board changes.
///
/// Flushes all pending unsettled entries and open batches for `prev_board` (or any pending
/// non-`new_board` scopes when `prev_board` is `None`) directly into each flushed board's
/// event log (never into `new_board`), drops any remaining state for non-active scopes, and
/// invalidates any pending settle timer.
pub(crate) fn on_board_switch(prev_board: Option<[u8; 32]>, new_board: [u8; 32]) {
    let prev_scope = prev_board.as_ref().map(scope_hex);
    let new_scope = scope_hex(&new_board);
    let flushed_by_scope = RUNTIME.with(|rt| {
        rt.borrow_mut()
            .switch_scope(prev_scope.as_deref(), &new_scope)
    });
    for (scope, events) in flushed_by_scope {
        let board = match prev_board {
            Some(prev) if prev_scope.as_deref() == Some(scope.as_str()) => Some(prev),
            _ => parse_scope_hex(&scope),
        };
        if let Some(board) = board {
            for ev in events {
                let data = event_data_value(&ev);
                crate::storage::events::log_on_board(board, &ev.log_dir, ev.kind, data);
            }
        }
    }
}

/// Register the declarative auto-capture configuration (`CaptureConfig` JSON).
/// Passing `"{}"` (empty `rules`) disables auto-capture.
#[wasm_bindgen(js_name = configureAutoCapture)]
pub fn configure_auto_capture(config_json: String) -> Result<(), JsValue> {
    RUNTIME
        .with(|rt| rt.borrow_mut().configure_json(&config_json))
        .map_err(|e| JsValue::from_str(&e))
}

/// Replace the per-writer provenance context tags (JSON object, e.g.
/// `{"author":"alice","client":"web"}`) merged into every captured event.
#[wasm_bindgen(js_name = setCaptureContext)]
pub fn set_capture_context(context_json: String) -> Result<(), JsValue> {
    RUNTIME
        .with(|rt| rt.borrow_mut().set_context_json(&context_json))
        .map_err(|e| JsValue::from_str(&e))
}

/// Begin a multi-file capture batch on the active board and return its batch token.
/// Nested calls are re-entrant and share the outer batch token.
#[wasm_bindgen(js_name = beginCaptureBatch)]
pub fn begin_capture_batch() -> String {
    let scope = scope_hex(&crate::storage::opfs::active_board());
    RUNTIME.with(|rt| rt.borrow_mut().begin_batch(&scope))
}

/// Close a capture batch previously opened with `beginCaptureBatch` and append
/// all buffered events for the batch to the active board's event log.
#[wasm_bindgen(js_name = endCaptureBatch)]
pub async fn end_capture_batch(token: String) {
    let board = crate::storage::opfs::active_board();
    let scope = scope_hex(&board);
    let events = RUNTIME.with(|rt| rt.borrow_mut().end_batch(&scope, &token));
    emit_events_on_board(board, events).await;
}

/// Immediately flush all pending unsettled auto-capture entries for the active board.
#[wasm_bindgen(js_name = flushAutoCapture)]
pub async fn flush_auto_capture() {
    let board = crate::storage::opfs::active_board();
    let scope = scope_hex(&board);
    let events = RUNTIME.with(|rt| rt.borrow_mut().flush_scope(&scope));
    emit_events_on_board(board, events).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::sync::capture::{KIND_FILE_UPDATE, KIND_RECORD_CREATE, KIND_RECORD_UPDATE};
    use wasm_bindgen_test::*;

    const SAMPLE_CONFIG: &str = r#"{
        "rules": [
            { "pattern": "tickets/*/row.toml", "format": "record", "ignore_fields": ["updated_at"] },
            { "pattern": "tickets/*/card.md", "format": { "markdown": { "heading": true } }, "settle_ms": 1500, "max_wait_ms": 5000 }
        ],
        "context": { "author": "alice", "client": "web" }
    }"#;

    #[wasm_bindgen_test]
    fn disabled_by_default_and_gated_by_rules() {
        let mut rt = CaptureRuntime::new();
        assert!(!rt.should_capture("tickets/tk_1/row.toml"));

        rt.configure_json(SAMPLE_CONFIG).unwrap();
        assert!(rt.should_capture("tickets/tk_1/row.toml"));
        assert!(rt.should_capture("tickets/tk_1/card.md"));
        assert!(!rt.should_capture("unrelated.txt"));
        assert!(!rt.should_capture("events/abc.jsonl"));
        assert!(!rt.should_capture("log.wal"));
        assert!(!rt.should_capture(".git/HEAD"));

        // Invalid JSON rejected without corrupting state.
        assert!(rt.configure_json("not json").is_err());
        assert!(rt.should_capture("tickets/tk_1/row.toml"));

        // Empty config disables capture again.
        rt.configure_json("{}").unwrap();
        assert!(!rt.should_capture("tickets/tk_1/row.toml"));
    }

    #[wasm_bindgen_test]
    fn set_context_updates_provenance_and_rejects_non_object() {
        let mut rt = CaptureRuntime::new();
        rt.configure_json(SAMPLE_CONFIG).unwrap();
        assert!(rt.set_context_json("[1,2,3]").is_err());

        rt.set_context_json(r#"{"author":"bob","client":"web"}"#)
            .unwrap();
        let action = rt.record_write(
            "board-a",
            "tickets/tk_1/row.toml",
            None,
            b"column = \"Todo\"\n",
            100,
        );
        let CaptureAction::EmitNow(ev) = action else {
            panic!("expected EmitNow, got {action:?}");
        };
        assert_eq!(ev.kind, KIND_RECORD_CREATE);
        let json: serde_json::Value = serde_json::from_str(&ev.data_json()).unwrap();
        assert_eq!(json["author"], "bob");
        assert_eq!(json["client"], "web");
    }

    #[wasm_bindgen_test]
    fn settle_timer_generation_and_board_switch_isolation() {
        let mut rt = CaptureRuntime::new();
        rt.configure_json(SAMPLE_CONFIG).unwrap();

        let a1 = rt.record_write(
            "board-a",
            "tickets/tk_1/card.md",
            Some(b"# Old\n"),
            b"# New 1\n",
            1000,
        );
        assert!(matches!(a1, CaptureAction::ScheduleWake(2500)));
        let (gen1, delay1) = rt.plan_timer("board-a", 1000).expect("timer armed");
        assert_eq!(delay1, 1500);

        // Rapid second edit bumps due_ms to 3000; existing earlier timer stays armed.
        let a2 = rt.record_write(
            "board-a",
            "tickets/tk_1/card.md",
            Some(b"# New 1\n"),
            b"# New 2\n",
            1500,
        );
        assert!(matches!(a2, CaptureAction::ScheduleWake(3000)));
        assert!(rt.plan_timer("board-a", 1500).is_none());

        // Timer fires at t=2500 before new due_ms=3000 -> no events yet, follow-up timer armed for 500ms.
        let outcome = rt.on_timer_fire(gen1, "board-a", 2500).unwrap();
        assert!(outcome.events.is_empty());
        let (gen2, delay2) = outcome.next_timer.expect("follow-up timer");
        assert_eq!(delay2, 500);

        // Switching board before gen2 fires flushes board-a and invalidates gen2.
        let flushed = rt.switch_scope(Some("board-a"), "board-b");
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].0, "board-a");
        assert_eq!(flushed[0].1.len(), 1);
        assert_eq!(flushed[0].1[0].kind, KIND_FILE_UPDATE);
        assert_eq!(flushed[0].1[0].path, "tickets/tk_1/card.md");

        // Stale timer gen2 is ignored when it fires later on board-b.
        assert!(rt.on_timer_fire(gen2, "board-b", 3000).is_none());
    }

    #[wasm_bindgen_test]
    fn batch_groups_events_and_respects_scope() {
        let mut rt = CaptureRuntime::new();
        rt.configure_json(SAMPLE_CONFIG).unwrap();

        let tok = rt.begin_batch("board-a");
        assert_eq!(
            rt.record_write(
                "board-a",
                "tickets/tk_1/row.toml",
                Some(b"column = \"Todo\"\n"),
                b"column = \"Done\"\n",
                100,
            ),
            CaptureAction::None
        );
        assert_eq!(
            rt.record_write(
                "board-a",
                "tickets/tk_1/card.md",
                Some(b"# A\n"),
                b"# B\n",
                105,
            ),
            CaptureAction::None
        );

        let events = rt.end_batch("board-a", &tok);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, KIND_RECORD_UPDATE);
        assert_eq!(events[1].kind, KIND_FILE_UPDATE);
        assert_eq!(events[0].batch.as_deref(), Some(tok.as_str()));
        assert_eq!(events[1].batch.as_deref(), Some(tok.as_str()));
    }

    #[wasm_bindgen_test]
    fn switch_scope_drains_open_batch_and_unsettled_entries() {
        let mut rt = CaptureRuntime::new();
        rt.configure_json(SAMPLE_CONFIG).unwrap();

        // Pending unsettled entry on board-a.
        assert!(matches!(
            rt.record_write(
                "board-a",
                "tickets/tk_1/card.md",
                Some(b"# Old\n"),
                b"# New\n",
                1000,
            ),
            CaptureAction::ScheduleWake(_)
        ));
        // Open batch on board-a that is never explicitly ended before switch.
        let tok = rt.begin_batch("board-a");
        assert_eq!(
            rt.record_write(
                "board-a",
                "tickets/tk_2/row.toml",
                None,
                b"column = \"Todo\"\n",
                1010,
            ),
            CaptureAction::None
        );

        let flushed = rt.switch_scope(Some("board-a"), "board-b");
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].0, "board-a");
        assert_eq!(flushed[0].1.len(), 2);
        assert_eq!(flushed[0].1[0].path, "tickets/tk_2/row.toml");
        assert_eq!(flushed[0].1[0].batch.as_deref(), Some(tok.as_str()));
        assert_eq!(flushed[0].1[1].path, "tickets/tk_1/card.md");
        assert_eq!(flushed[0].1[1].batch, None);

        // Ending the old batch after switching produces nothing.
        assert!(rt.end_batch("board-a", &tok).is_empty());
        assert!(rt.end_batch("board-b", &tok).is_empty());
    }

    #[wasm_bindgen_test]
    fn switch_scope_prev_none_empty_is_noop() {
        let mut rt = CaptureRuntime::new();
        rt.configure_json(SAMPLE_CONFIG).unwrap();
        let new_board = [0xab; 32];
        let new_scope = scope_hex(&new_board);
        assert!(rt.switch_scope(None, &new_scope).is_empty());
    }

    #[wasm_bindgen_test]
    fn switch_scope_prev_none_flushes_pending_pre_connect_scope() {
        let mut rt = CaptureRuntime::new();
        rt.configure_json(SAMPLE_CONFIG).unwrap();
        let pre_board = [0x11; 32];
        let new_board = [0x22; 32];
        let pre_scope = scope_hex(&pre_board);
        let new_scope = scope_hex(&new_board);

        // Pending unsettled write + open batch on pre-connect scope.
        assert!(matches!(
            rt.record_write(
                &pre_scope,
                "tickets/tk_1/card.md",
                Some(b"# Old\n"),
                b"# Pre-connect\n",
                1000,
            ),
            CaptureAction::ScheduleWake(_)
        ));
        let (gen, _) = rt.plan_timer(&pre_scope, 1000).expect("timer armed");
        let tok = rt.begin_batch(&pre_scope);
        assert_eq!(
            rt.record_write(
                &pre_scope,
                "tickets/tk_2/row.toml",
                None,
                b"column = \"Todo\"\n",
                1010,
            ),
            CaptureAction::None
        );

        // Also stage a pending entry already on new_scope; it must be retained.
        assert!(matches!(
            rt.record_write(
                &new_scope,
                "tickets/tk_3/card.md",
                None,
                b"# New board\n",
                1020,
            ),
            CaptureAction::ScheduleWake(_)
        ));

        let flushed = rt.switch_scope(None, &new_scope);
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].0, pre_scope);
        assert_eq!(parse_scope_hex(&flushed[0].0), Some(pre_board));
        assert_eq!(flushed[0].1.len(), 2);
        assert_eq!(flushed[0].1[0].path, "tickets/tk_2/row.toml");
        assert_eq!(flushed[0].1[0].batch.as_deref(), Some(tok.as_str()));
        assert_eq!(flushed[0].1[1].path, "tickets/tk_1/card.md");
        assert_eq!(flushed[0].1[1].batch, None);

        // Armed timer from pre-connect scope was invalidated, and new_scope entry remains.
        assert!(rt.on_timer_fire(gen, &new_scope, 3000).is_none());
        let remaining = rt.flush_scope(&new_scope);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].path, "tickets/tk_3/card.md");

        // parse_scope_hex rejects malformed scope strings.
        assert_eq!(parse_scope_hex("short"), None);
        assert_eq!(parse_scope_hex(&"z".repeat(64)), None);
    }
    async fn read_active_events() -> Vec<serde_json::Value> {
        let raw = crate::storage::events::read_events(Some(String::new())).await;
        serde_json::from_str(&raw).expect("valid events JSON array")
    }

    #[wasm_bindgen_test]
    async fn opfs_local_write_bytes_and_delete_emit_events() {
        let board = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(board);
        configure_auto_capture(
            r#"{
                "rules": [
                    { "pattern": "tickets/*/row.toml", "format": "record" },
                    { "pattern": "assets/*", "format": "blob" }
                ],
                "context": { "author": "alice", "client": "web" }
            }"#
            .into(),
        )
        .unwrap();

        crate::storage::file::write_file(
            "tickets/tk_1/row.toml".into(),
            "column = \"Todo\"\n".into(),
        )
        .await
        .unwrap();
        crate::storage::file::write_file(
            "tickets/tk_1/row.toml".into(),
            "column = \"Done\"\n".into(),
        )
        .await
        .unwrap();
        crate::storage::file::write_file_bytes("assets/logo.bin".into(), vec![1, 2, 3, 4])
            .await
            .unwrap();
        assert!(
            crate::storage::file::delete_file("tickets/tk_1/row.toml".into())
                .await
                .unwrap()
        );
        assert!(
            crate::storage::file::delete_file("assets/logo.bin".into())
                .await
                .unwrap()
        );

        let events = read_active_events().await;
        assert_eq!(events.len(), 5, "events: {events:?}");

        assert_eq!(events[0]["kind"], "record.create");
        assert_eq!(events[0]["path"], "tickets/tk_1/row.toml");
        assert_eq!(events[0]["author"], "alice");
        assert_eq!(events[0]["client"], "web");

        assert_eq!(events[1]["kind"], "record.update");
        assert_eq!(events[1]["path"], "tickets/tk_1/row.toml");
        assert_eq!(events[1]["set"]["column"]["from"], "Todo");
        assert_eq!(events[1]["set"]["column"]["to"], "Done");

        assert_eq!(events[2]["kind"], "file.create");
        assert_eq!(events[2]["path"], "assets/logo.bin");
        assert_eq!(events[2]["bytes"], 4);

        assert_eq!(events[3]["kind"], "record.delete");
        assert_eq!(events[3]["path"], "tickets/tk_1/row.toml");

        assert_eq!(events[4]["kind"], "file.delete");
        assert_eq!(events[4]["path"], "assets/logo.bin");

        configure_auto_capture("{}".into()).unwrap();
    }

    #[wasm_bindgen_test]
    async fn opfs_remote_merge_emits_zero_capture_events() {
        let board = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(board);
        configure_auto_capture(
            r#"{
                "rules": [
                    { "pattern": "tickets/*/row.toml", "format": "record" },
                    { "pattern": "assets/*", "format": "blob" }
                ]
            }"#
            .into(),
        )
        .unwrap();

        crate::storage::opfs::queue_merged_file(
            board,
            "assets/remote.bin".into(),
            vec![9, 8, 7],
            || {},
        );
        crate::storage::opfs::queue_merged_file(
            board,
            "tickets/tk_r/row.toml".into(),
            b"column = \"Remote\"\n".to_vec(),
            || {},
        );
        crate::storage::opfs::writes_settled(board, None).await;
        assert_eq!(
            crate::storage::opfs::read_path_bytes_in(&board, "assets/remote.bin").await,
            Some(vec![9, 8, 7])
        );

        flush_auto_capture().await;
        crate::storage::events::push_unsynced(board).await;
        let events = read_active_events().await;
        let captured: Vec<_> = events
            .iter()
            .filter(|ev| {
                ev["kind"]
                    .as_str()
                    .is_some_and(|k| k.starts_with("file.") || k.starts_with("record."))
            })
            .collect();
        assert!(captured.is_empty(), "remote merge must emit 0 capture events: {captured:?}");

        configure_auto_capture("{}".into()).unwrap();
    }

    #[wasm_bindgen_test]
    async fn opfs_settle_ms_coalesces_rapid_writes_and_flushes() {
        let board = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(board);
        configure_auto_capture(SAMPLE_CONFIG.into()).unwrap();

        crate::storage::file::write_file("tickets/tk_1/card.md".into(), "# Draft 1\n".into())
            .await
            .unwrap();
        crate::storage::file::write_file("tickets/tk_1/card.md".into(), "# Draft 2\n".into())
            .await
            .unwrap();
        crate::storage::file::write_file("tickets/tk_1/card.md".into(), "# Final\n".into())
            .await
            .unwrap();

        assert!(
            read_active_events().await.is_empty(),
            "writes within settle_ms must remain buffered before flush"
        );

        flush_auto_capture().await;
        let events = read_active_events().await;
        assert_eq!(events.len(), 1, "events: {events:?}");
        assert_eq!(events[0]["kind"], "file.create");
        assert_eq!(events[0]["path"], "tickets/tk_1/card.md");
        assert_eq!(events[0]["heading"], "Final");

        configure_auto_capture("{}".into()).unwrap();
    }

    #[wasm_bindgen_test]
    async fn opfs_board_switch_flushes_pending_and_open_batch_without_leak() {
        let board_a = riftpipe_core::security::crypto::generate_secret();
        let board_b = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(board_a);
        configure_auto_capture(SAMPLE_CONFIG.into()).unwrap();

        crate::storage::file::write_file(
            "tickets/tk_1/card.md".into(),
            "# Board A Card\n".into(),
        )
        .await
        .unwrap();
        let tok = begin_capture_batch();
        crate::storage::file::write_file(
            "tickets/tk_2/row.toml".into(),
            "column = \"Doing\"\n".into(),
        )
        .await
        .unwrap();

        assert!(
            read_active_events().await.is_empty(),
            "pending unsettled and batched writes must not emit before switch"
        );

        crate::storage::opfs::set_active_board(board_b);
        // Drain the tab's event writer queue so fire-and-forget switch flushes land in OPFS.
        crate::storage::events::push_unsynced(board_a).await;

        assert!(
            read_active_events().await.is_empty(),
            "flushed events from board_a must never leak into board_b"
        );

        // Ending the stale batch token on board_b must be a no-op.
        end_capture_batch(tok.clone()).await;
        assert!(read_active_events().await.is_empty());

        // Switch back to board_a and verify both events landed in board_a's log.
        crate::storage::opfs::set_active_board(board_a);
        let events_a = read_active_events().await;
        assert_eq!(events_a.len(), 2, "board_a events: {events_a:?}");
        assert_eq!(events_a[0]["path"], "tickets/tk_2/row.toml");
        assert_eq!(events_a[0]["kind"], "record.create");
        assert_eq!(events_a[0]["batch"], tok);
        assert_eq!(events_a[1]["path"], "tickets/tk_1/card.md");
        assert_eq!(events_a[1]["kind"], "file.create");
        assert_eq!(events_a[1]["heading"], "Board A Card");
        assert!(events_a[1].get("batch").is_none());

        configure_auto_capture("{}".into()).unwrap();
    }
}
