//! Opt-in User Timing for the mesh's recovery work. On only when the page sets
//! `globalThis.__riftpipePerf` before riftpipe loads (riftboard's e2e `tracePerf` does), so a
//! normal page pays one cached flag check per span.

use std::cell::OnceCell;
use wasm_bindgen::JsValue;

thread_local! {
    static PERFORMANCE: OnceCell<Option<JsValue>> = const { OnceCell::new() };
}

fn performance() -> Option<JsValue> {
    PERFORMANCE.with(|cell| {
        cell.get_or_init(|| {
            let global = js_sys::global();
            let on = js_sys::Reflect::get(&global, &"__riftpipePerf".into()).ok()?;
            if !on.is_truthy() {
                return None;
            }
            js_sys::Reflect::get(&global, &"performance".into()).ok().filter(|p| p.is_object())
        })
        .clone()
    })
}

/// A span's start: `performance.now()`, or `None` when timing is off.
pub(crate) fn start() -> Option<f64> {
    let performance = performance()?;
    let now = js_sys::Reflect::get(&performance, &"now".into()).ok()?;
    js_sys::Function::from(now).call0(&performance).ok()?.as_f64()
}

/// Record `performance.measure(name, { start, end: now })` for a span begun with [`start`].
pub(crate) fn measure(name: &str, start: Option<f64>) {
    let (Some(start), Some(performance), Some(end)) = (start, performance(), self::start()) else {
        return;
    };
    let options = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&options, &"start".into(), &start.into());
    let _ = js_sys::Reflect::set(&options, &"end".into(), &end.into());
    if let Ok(measure) = js_sys::Reflect::get(&performance, &"measure".into()) {
        let _ = js_sys::Function::from(measure).call2(&performance, &name.into(), &options);
    }
}

/// `performance.now()` (ms since the page's navigation began), whether or not timing is on:
/// for log lines that say when, in the page's life, something happened.
pub(crate) fn page_ms() -> Option<f64> {
    let global = js_sys::global();
    let performance = js_sys::Reflect::get(&global, &"performance".into()).ok().filter(|p| p.is_object())?;
    let now = js_sys::Reflect::get(&performance, &"now".into()).ok()?;
    js_sys::Function::from(now).call0(&performance).ok()?.as_f64()
}
