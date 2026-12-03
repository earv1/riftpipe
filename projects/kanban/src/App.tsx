import { createMemo, createSignal, onMount, For, Show } from "solid-js";
import { createStore, reconcile } from "solid-js/store";
import { getBoard, cleanLeftovers, addCard, patchCard, flushPendingEdits, connectPeer, newBoard, watch, storageSupported, auth, meshStatus, onMeshStatus, historyEvents, knownTitles, listQuarantine, restoreQuarantine, boardId, readVotes, vote, listProjects, createProject, isEventLogPath, migrateRootBoard, type AccessMode, type AuthState, type PendingRequest, type Member, type Card, type MeshStatus, type Viewer } from "./api.ts";
import { restoreMessage } from "./quarantine.ts";
import { isCanvasPath } from "./canvas.ts";
import { CardDetail } from "./CardDetail.tsx";
import { ActivityPanel } from "./ActivityPanel.tsx";

// Until step 12 (routes + first-project form): the one project this page shows.
const BOOT_PROJECT = "my-board";

export function App() {
  const [board, setBoard] = createStore<{
    title: string;
    columns: string[];
    cards: Card[];
    leftovers: string[];
    loaded: boolean;
  }>({ title: "", columns: [], cards: [], leftovers: [], loaded: false });

  const [openId, setOpenId] = createSignal<string | null>(null);
  // Per-card 👍 tally — a local view folded from the synced `votes.wal` log.
  const [votes, setVotes] = createSignal<Record<string, number>>({});
  const [detailTick, setDetailTick] = createSignal(0);
  // OPFS failed at runtime (e.g. WebKit without working storage) — the board
  // is view-only and nothing persists; say so instead of spinning forever.
  const [storageBroken, setStorageBroken] = createSignal(false);
  // Auth/login state (from the lib): whether the board is locked (has an
  // author), and whether this device is the author / authorized to write.
  const [authState, setAuthState] = createSignal<AuthState>(
    {
      locked: false, device: "", authorized: false, isAuthor: false, author: "", requested: false, canRead: true,
      access: "editor", canWrite: true, epoch: 0, isAdmin: false, passkeys: 0, passkeyHere: false,
    },
  );
  // The author's inbox: who has asked for write access (device id + safety code).
  const [pending, setPending] = createSignal<PendingRequest[]>([]);
  // Every authorized device (restricted boards): lets the owner remove one.
  const [members, setMembers] = createSignal<Member[]>([]);
  // Whether this page can use passkey device-linking (secure domain origin;
  // wasm is only initialized by the time refreshAuth first runs).
  const [canPasskey, setCanPasskey] = createSignal(false);
  const [passkeyMsg, setPasskeyMsg] = createSignal("");
  // Live peer-to-peer connection status (waiting/connected/reconnecting/offline),
  // from the lib: a status pill in the header.
  const [mesh, setMesh] = createSignal<MeshStatus>({ state: "idle", peers: 0 });
  const meshLabel = (s: MeshStatus) =>
    ({
      waiting: "waiting for peers…",
      connected: `● connected · ${s.peers}`,
      reconnecting: "reconnecting…",
      offline: "offline — edits are saved and sync when you're back",
      idle: "",
    })[s.state];
  const refreshAuth = () => {
    setAuthState(auth.state());
    setPending(auth.pending());
    setMembers(auth.members());
    setCanPasskey(auth.passkeySupported());
  };
  const lock = () => { auth.lockBoard(); refreshAuth(); };
  const askForAccess = () => { auth.requestAccess(); refreshAuth(); };
  const approve = (device: string) => { auth.grantDevice(device); refreshAuth(); };
  const revoke = (device: string) => { auth.revokeDevice(device); refreshAuth(); };
  // A non-member of a claimed board (a Viewer-board link-holder, or no access at all on a
  // Restricted one): the board and the card drawer are read-only (the lib wouldn't send
  // its edits anyway).
  const readOnly = () => authState().locked && !authState().canWrite;
  /** Create BOOT_PROJECT when it's missing and this board is writable (replaced in step 12). */
  const bootProject = async () => {
    if (readOnly()) return;
    if ((await listProjects()).some((p) => p.slug === BOOT_PROJECT)) return;
    try { await createProject(BOOT_PROJECT, "My Board"); } catch { /* another tab created it */ }
  };
  // A non-member of a Restricted board sees no content at all — not even cards it read
  // while the board was open (or before it was removed).
  const noAccess = () => authState().locked && !authState().authorized && authState().access === "restricted";
  // The Share dialog: the link, and (Admins) the general-access dial.
  const [showShare, setShowShare] = createSignal(false);
  // `false` when the lib refused (not an Admin, already that mode): the caller puts the
  // dropdown back on the board's real setting.
  const setAccess = (m: AccessMode): boolean => { const ok = auth.setAccess(m); refreshAuth(); return ok; };
  const accessLabel = (a: AccessMode) =>
    ({
      restricted: "Restricted — only people you approve",
      viewer: "Anyone with the link can view",
      editor: "Anyone with the link can edit",
    })[a];
  const claimPasskey = async () => {
    setPasskeyMsg("");
    if (!(await auth.claimWithPasskey())) setPasskeyMsg("passkey not set up (cancelled or unsupported)");
    refreshAuth();
  };
  const linkPasskey = async () => {
    setPasskeyMsg("");
    if (!(await auth.linkWithPasskey())) setPasskeyMsg("couldn't link with a passkey (cancelled, or not this board's passkey)");
    refreshAuth();
  };

  // A mesh peer announced a different riftpipe protocol version (or predates
  // versioning). Detection lives in the library; we only render its event.
  const [versionMismatch, setVersionMismatch] = createSignal<{ theirs: number; ours: number } | null>(null);
  // Drag-and-drop: which card is being dragged, and which column is hovered.
  const [draggedId, setDraggedId] = createSignal<string | null>(null);
  const [dragOverCol, setDragOverCol] = createSignal<string | null>(null);
  // The board-wide Activity panel, and this device's id (for "You" labels).
  const [showActivity, setShowActivity] = createSignal(false);
  const [myId, setMyId] = createSignal("");
  // Files a pre-board-scoping version left in the quarantine (.legacy-root/): listed in a small
  // "Recovered files" panel; restoring moves them into this board (out of the quarantine).
  const [quarantine, setQuarantine] = createSignal<string[]>([]);
  const [showQuarantine, setShowQuarantine] = createSignal(false);
  const [quarantineMsg, setQuarantineMsg] = createSignal("");
  const refreshQuarantine = async () => {
    try { setQuarantine(await listQuarantine()); } catch { /* storage unavailable */ }
  };
  const restoreFiles = async (paths: string[]) => {
    if (readOnly()) return;
    const what = paths.length === 1 ? paths[0] : `${paths.length} files`;
    if (!confirm(`Restore ${what} into this board? Everyone on this board will get ${paths.length === 1 ? "it" : "them"}.`)) return;
    const board = boardId();
    let restored: string[] | null = null;
    let error: string | undefined;
    try {
      restored = await restoreQuarantine(paths);
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    }
    let remaining = quarantine();
    try { remaining = await listQuarantine(); setQuarantine(remaining); } catch { /* storage unavailable */ }
    setQuarantineMsg(restoreMessage({ requested: paths, restored, remaining, error, boardChanged: boardId() !== board }));
    void refresh();
  };

  // Board reloads so far — exposed for e2e to prove events/* changes don't
  // trigger them.
  let refreshCount = 0;

  // An old single board at the tree root moves into a project (one run at a time per tab; it
  // is idempotent, so a run triggered by its own writes is a no-op).
  let migrating: Promise<unknown> | null = null;
  const migrate = () =>
    (migrating ??= migrateRootBoard().catch(() => null).finally(() => { migrating = null; }));
  // Root files can arrive one by one (a quarantine restore, an old-version peer syncing), and
  // a run that sees tickets/ before board.md would pick the fallback slug: migrate 1 s after
  // the last root-board change instead.
  let migrateTimer: ReturnType<typeof setTimeout> | null = null;
  const scheduleMigrate = () => {
    if (migrateTimer) clearTimeout(migrateTimer);
    migrateTimer = setTimeout(() => {
      migrateTimer = null;
      if (!readOnly()) void migrate().then(() => refresh());
    }, 1000);
  };

  // Reload the whole board (cheap — it's local OPFS) and nudge an open card.
  const refresh = async () => {
    try {
      await bootProject();
      refreshCount++;
      const b = await getBoard(BOOT_PROJECT);
      setBoard("title", b.title);
      setBoard("columns", reconcile(b.columns));
      setBoard("cards", reconcile(b.cards, { key: "id" }));
      setBoard("leftovers", reconcile(b.leftovers));
      setVotes(await readVotes(BOOT_PROJECT));
      setBoard("loaded", true);
      if (openId()) setDetailTick((n) => n + 1);
    } catch (_e) {
      // Transient once loaded — the next event retries. But if the very first
      // load fails, storage is broken: show a default board + warning rather
      // than an eternal spinner.
      if (!board.loaded) {
        setBoard("title", "My Board");
        setBoard("columns", reconcile(["Todo", "Doing", "Done"]));
        setBoard("cards", reconcile([], { key: "id" }));
        setBoard("loaded", true);
        setStorageBroken(true);
      }
    }
  };

  onMount(() => {
    (globalThis as any).riftpipe.boardRefreshes = () => refreshCount;

    // One subscription for every change to the synced tree — our own edits, a
    // peer's merged edit, or another tab in this profile. All funnel through the
    // file API's `watch`; each re-reads the board. The event log lives under
    // events/ and doesn't affect the board view, so skip those. No SSE, no server.
    // Live sketch strokes rewrite a canvas log up to 20×/s; the Sketch watches those itself.
    watch((path) => {
      if (isEventLogPath(path) || isCanvasPath(path)) return;
      // A root-board file (never shown) may be an old board settling in — migrate, don't refresh.
      if (path === "board.md" || path.startsWith("tickets/")) { scheduleMigrate(); return; }
      // An in-tab board switch: the new tree may hold an old root board.
      if (path === "") scheduleMigrate();
      void refresh();
    });

    // Live connection status for the header pill.
    onMeshStatus(setMesh);

    // Connect P2P when the URL carries a connection id / ticket. No id =>
    // single-player, no server. Merges arrive via `watch` above.
    let lastHash: string | null = null; // null => never connected (empty hash is valid)
    const connect = async () => {
      if (location.hash === lastHash) return; // e.g. the host writing its own ticket
      lastHash = location.hash;
      // A board switch is coming: settle pending card.edit events on the board
      // they were typed on (they're dropped if it has already switched).
      await flushPendingEdits();
      try {
        await connectPeer();
      } catch (_e) {
        // no peer / signaling unavailable — runs fine solo
      }
      lastHash = location.hash; // a host may have just set the hash; don't re-trigger
    };

    (async () => {
      if (!readOnly()) await migrate();
      await refresh();
      await refreshQuarantine();
      setMyId(auth.deviceId());
      await connect();
      await refreshQuarantine();
      setMesh(meshStatus());
      refreshAuth();
    })();

    // Poll the lib's auth state — it changes as the board is locked or as
    // grants/genesis arrive from peers over the mesh.
    setInterval(refreshAuth, 2000);

    // Pasting a share link into this tab changes the hash — reconnect to it.
    // The new board's status replaces the old one's on the pill straight away.
    window.addEventListener("hashchange", () => void connect().then(() => { setMesh(meshStatus()); void refreshQuarantine(); }));

    // The library fires this when a peer speaks a different protocol version.
    window.addEventListener("riftpipe:protocol-mismatch", (e) => {
      try {
        const d = JSON.parse((e as CustomEvent<string>).detail);
        setVersionMismatch({ theirs: d.theirs, ours: d.ours });
      } catch (_e) {
        setVersionMismatch({ theirs: -1, ours: -1 });
      }
    });

    // Escape closes the Share dialog, else the Activity panel (not while a card
    // drawer is on top).
    window.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && showShare()) {
        setShowShare(false);
        return;
      }
      if (e.key === "Escape" && showActivity() && !openId()) closeActivity();
    });
  });

  // Closing the panel hands focus back to its toggle.
  let activityToggle: HTMLButtonElement | undefined;
  const closeActivity = () => {
    setShowActivity(false);
    activityToggle?.focus();
  };

  // History: titles of cards that no longer exist (or were renamed) come from
  // the log itself; live cards use their current title.
  const pastTitles = createMemo(() => knownTitles(historyEvents()));
  const titleOf = (id: string) => board.cards.find((c) => c.id === id)?.title ?? pastTitles().get(id) ?? id;
  const viewer = (): Viewer => ({ me: myId(), owner: authState().author });

  const cardsIn = (col: string): Card[] =>
    board.cards
      .filter((c) => c.column === col)
      .sort((a, b) => a.position - b.position);

  const toggleDone = async (card: Card) => {
    if (readOnly()) return;
    // SSE round-trip (file write → watchFs → event) delivers the update.
    await patchCard(BOOT_PROJECT, card.id, { done: !card.done });
  };

  // Drop a card into a column: move it (and append to the bottom of that column).
  const moveToColumn = async (cardId: string, col: string) => {
    if (readOnly()) return;
    const card = board.cards.find((c) => c.id === cardId);
    if (!card || card.column === col) return;
    const end = board.cards
      .filter((c) => c.column === col)
      .reduce((m, c) => Math.max(m, c.position), 0) + 1;
    await patchCard(BOOT_PROJECT, cardId, { column: col, position: end });
  };

  return (
    <Show when={board.loaded} fallback={<div class="loading">loading…</div>}>
      <Show when={!storageSupported() || storageBroken()}>
        <div class="storage-warning">
          This browser can't store boards (OPFS unavailable — needs Safari/iOS
          18.4+, Chrome, Edge, or Firefox). You can look around, but edits
          won't be saved or synced.
        </div>
      </Show>
      <Show when={versionMismatch()}>
        {(m) => (
          <div class="version-warning">
            A connected peer runs a different riftpipe version
            {m().theirs >= 0 ? ` (theirs v${m().theirs}, yours v${m().ours})` : ""} —
            sync with it may be incomplete. Everyone should reload or update to
            the same version.
          </div>
        )}
      </Show>
      <header classList={{ topbar: true, "with-activity": showActivity() }}>
        <h1>{board.title}</h1>
        <Show when={mesh().state !== "idle"}>
          <span class={`mesh-status ${mesh().state}`} title="peer-to-peer connection">
            {meshLabel(mesh())}
          </span>
        </Show>
        <div class="topbar-actions">
          <button class="share-btn" title="Share this board and set who can open it" onClick={() => setShowShare(true)}>
            Share
          </button>
          <button
            ref={activityToggle}
            classList={{ "activity-toggle": true, active: showActivity() }}
            title="Board history"
            aria-expanded={showActivity()}
            aria-controls="activity-panel"
            onClick={() => setShowActivity((v) => !v)}
          >
            Activity
          </button>
          <Show when={quarantine().length > 0}>
            <button
              classList={{ "quarantine-toggle": true, active: showQuarantine() }}
              title="Files from an older version of this app, kept aside on this device (never synced)"
              aria-expanded={showQuarantine()}
              aria-controls="quarantine-panel"
              onClick={() => setShowQuarantine((v) => !v)}
            >
              Recovered files ({quarantine().length})
            </button>
          </Show>
          <button
            class="new-board"
            title="Start a fresh, empty board with a new share link"
            onClick={() => {
              if (
                confirm(
                  "Start a fresh board? This clears the local board and its share link.",
                )
              ) {
                void newBoard();
              }
            }}
          >
            New board
          </button>
        </div>
      </header>
      <Show when={showShare()}>
        <>
          <div class="share-backdrop" onClick={() => setShowShare(false)} />
          <div class="share-dialog" role="dialog" aria-label="Share">
            <h3>Share “{board.title}”</h3>
            <div class="share-link">
              <input class="share-link-input" readOnly value={location.href} onFocus={(e) => e.currentTarget.select()} />
              <button class="copy-link-btn" onClick={() => void navigator.clipboard?.writeText(location.href)}>Copy link</button>
            </div>
            <label class="share-access">
              General access
              <select
                class="access-select"
                disabled={!(authState().locked && authState().isAdmin)}
                onChange={(e) => {
                  const select = e.currentTarget;
                  if (!setAccess(select.value as AccessMode)) select.value = authState().access;
                }}
              >
                <option value="restricted" selected={authState().access === "restricted"}>Restricted — only people you approve can open</option>
                <option value="viewer" selected={authState().access === "viewer"}>Anyone with the link — Viewer</option>
                <option value="editor" selected={authState().access === "editor"}>Anyone with the link — Editor</option>
              </select>
            </label>
            <Show when={!authState().locked}>
              <p class="auth-hint">Anyone with the link can edit. Claim the board to choose who can view or edit.</p>
              <button class="share-claim-btn" onClick={lock}>🔓 Claim board</button>
            </Show>
            <Show when={authState().locked && !authState().isAdmin}>
              <p class="auth-hint">Only the board's owner can change access.</p>
            </Show>
            <Show when={authState().locked && authState().isAdmin && authState().access === "restricted"}>
              <p class="auth-hint">People with the link see nothing until you approve them.</p>
            </Show>
            <button class="share-close" onClick={() => setShowShare(false)}>Done</button>
          </div>
        </>
      </Show>
      <div classList={{ "auth-bar": true, "with-activity": showActivity() }}>
        <Show when={!authState().locked}>
          <button
            class="lock-btn"
            title="Become this board's owner — only you (and people you approve) can read or edit"
            onClick={lock}
          >
            🔓 Claim board (you become the owner)
          </button>
          <Show when={canPasskey()}>
            <button class="passkey-claim-btn" title="Claim this board and register a passkey (Face ID / Touch ID / security key) — your other devices can then join with it, no approval needed" onClick={claimPasskey}>🔑 Claim with passkey</button>
          </Show>
          <span class="auth-hint">anyone with the link can edit until you claim it</span>
        </Show>
        <Show when={authState().locked && authState().isAdmin && authState().canRead}>
          <span class="auth-status owner">{authState().isAuthor ? "🔒 You own this board" : "🔒 Your device · board admin"}</span>
          <span class="auth-hint access-hint">{accessLabel(authState().access)}</span>
          <Show when={authState().passkeys > 0} fallback={<Show when={canPasskey()}><button class="passkey-add-btn" title="Register a passkey so your other devices can join with it" onClick={claimPasskey}>🔑 Add passkey</button></Show>}>
            <span class="auth-hint passkey-on">🔑 passkey on — your other devices can join with it</span>
          </Show>
          <Show
            when={pending().length > 0}
            fallback={<span class="auth-hint">no access requests — people who ask will show up here</span>}
          >
            <span class="auth-hint">access requests:</span>
            <For each={pending()}>
              {(req) => (
                <span class="req">
                  <span class="req-id" title={`device ${req.device}\nsafety code ${req.safety}`}>
                    {req.name || "someone"} · {req.device.slice(0, 8)}… · {req.safety}
                  </span>
                  <button class="approve-btn" onClick={() => approve(req.device)}>Approve</button>
                </span>
              )}
            </For>
          </Show>
          <Show when={members().some((m) => !m.me)}>
            <span class="auth-hint">members:</span>
            <For each={members().filter((m) => !m.me)}>
              {(m) => (
                <span class="member">
                  <span class="req-id" title={`device ${m.device}`}>{m.device.slice(0, 8)}… · {m.role}</span>
                  <Show when={!m.founder}>
                    <button class="revoke-btn" title="Remove this device — it can't read anything new" onClick={() => revoke(m.device)}>Remove</button>
                  </Show>
                </span>
              )}
            </For>
          </Show>
        </Show>
        <Show when={authState().locked && authState().authorized && !authState().isAdmin && authState().canRead}>
          <span class="auth-status editor">🔒 Claimed · you can edit</span>
        </Show>
        <Show when={authState().locked && authState().authorized && !authState().canRead}>
          <span class="auth-status pending-key">🔒 Claimed · approved — waiting for the board key</span>
        </Show>
        <Show when={authState().locked && !authState().authorized && authState().access === "restricted"}>
          <span class="auth-status no-access">🔒 Claimed · no access</span>
          <Show
            when={!authState().requested}
            fallback={<span class="auth-hint">✓ access requested — waiting for the owner to approve</span>}
          >
            <button class="ask-btn" onClick={askForAccess}>Ask to join</button>
          </Show>
          <Show when={canPasskey() && authState().passkeyHere}>
            <button class="passkey-link-btn" title="This is my board — join with my passkey (no approval needed)" onClick={linkPasskey}>🔑 Link with my passkey</button>
          </Show>
        </Show>
        <Show when={authState().locked && !authState().authorized && authState().access === "viewer"}>
          <span class="auth-status view-only">👁 View only · anyone with the link can view</span>
          <Show
            when={!authState().requested}
            fallback={<span class="auth-hint">✓ edit access requested — waiting for the owner to approve</span>}
          >
            <button class="ask-edit-btn" onClick={askForAccess}>Ask to edit</button>
          </Show>
          <Show when={canPasskey() && authState().passkeyHere}>
            <button class="passkey-link-btn" title="This is my board — join with my passkey (no approval needed)" onClick={linkPasskey}>🔑 Link with my passkey</button>
          </Show>
        </Show>
        <Show when={authState().locked && !authState().authorized && authState().access === "editor"}>
          <span class="auth-status link-editor">🔗 Anyone with the link can edit</span>
        </Show>
        <Show when={passkeyMsg()}><span class="auth-hint passkey-msg">{passkeyMsg()}</span></Show>
        <span class="device-id" title="this browser's device id">
          id: {authState().device.slice(0, 10)}…
        </span>
      </div>
      <Show when={board.leftovers.length > 0}>
        <div class="leftovers">
          <For each={board.leftovers}>
            {(id) => (
              <div class="leftover">
                <span>
                  Deleted card <code>{id}</code> left files behind (someone edited them while it was
                  being deleted).
                </span>
                <Show when={!readOnly()}>
                  <button
                    class="leftover-clean"
                    type="button"
                    onClick={() => void (async () => {
                      if (!confirm(`Remove the leftover files of deleted card ${id}? This syncs to everyone.`)) return;
                      await cleanLeftovers(BOOT_PROJECT, id);
                      void refresh();
                    })()}
                  >
                    Remove leftovers
                  </button>
                </Show>
              </div>
            )}
          </For>
        </div>
      </Show>
      <Show when={showQuarantine() && quarantine().length > 0}>
        <div class="quarantine" id="quarantine-panel">
          <p class="quarantine-intro">
            These files are from an older version of this app, kept aside on this device only. They may
            belong to another board — restoring puts them back in the shared tree (it leaves this list),
            where an old board becomes its own project, and syncs them to everyone here.
          </p>
          <ul class="quarantine-list">
            <For each={quarantine()}>
              {(p) => (
                <li class="quarantine-item">
                  <code>{p}</code>
                  <Show when={!readOnly()}>
                    <button type="button" class="quarantine-restore" onClick={() => void restoreFiles([p])}>Restore here</button>
                  </Show>
                </li>
              )}
            </For>
          </ul>
          <Show when={!readOnly()}>
            <button type="button" class="quarantine-restore-all" onClick={() => void restoreFiles(quarantine())}>Restore all</button>
          </Show>
        </div>
      </Show>
      {/* Outside the panel: a restore can empty `quarantine()` (nothing left to show there), but
          the result of that restore should still be readable. */}
      <Show when={quarantineMsg()}><p class="quarantine-msg">{quarantineMsg()}</p></Show>
      <Show when={noAccess()}>
        <p class="no-access-note">This board is restricted — its cards are hidden until the owner approves this device.</p>
      </Show>
      <main classList={{ columns: true, "with-activity": showActivity() }}>
        <For each={board.columns}>
          {(col) => (
            <section
              classList={{ column: true, "drag-over": dragOverCol() === col }}
              onDragOver={(e) => {
                e.preventDefault(); // allow drop
                setDragOverCol(col);
              }}
              onDragLeave={(e) => {
                // Only clear when truly leaving the column, not entering a child.
                if (!e.currentTarget.contains(e.relatedTarget as Node)) {
                  setDragOverCol((c) => (c === col ? null : c));
                }
              }}
              onDrop={(e) => {
                e.preventDefault();
                if (readOnly()) return;
                const id = e.dataTransfer?.getData("text/plain") || draggedId();
                setDragOverCol(null);
                setDraggedId(null);
                if (id) moveToColumn(id, col);
              }}
            >
              <h2 class="column-title">{col}</h2>
              <div class="cards">
                <For each={noAccess() ? [] : cardsIn(col)}>
                  {(card) => (
                    <article
                      classList={{
                        card: true,
                        done: card.done,
                        dragging: draggedId() === card.id,
                      }}
                      draggable={!readOnly()}
                      onDragStart={(e) => {
                        setDraggedId(card.id);
                        e.dataTransfer?.setData("text/plain", card.id);
                        if (e.dataTransfer) e.dataTransfer.effectAllowed = "move";
                      }}
                      onDragEnd={() => {
                        setDraggedId(null);
                        setDragOverCol(null);
                      }}
                    >
                      <input
                        type="checkbox"
                        checked={card.done}
                        disabled={readOnly()}
                        onChange={() => toggleDone(card)}
                      />
                      <span
                        class="title title-link"
                        onClick={() => setOpenId(card.id)}
                      >
                        {card.title}
                      </span>
                      <button
                        class="vote-btn"
                        type="button"
                        title="Vote — synced as an append-only log"
                        onClick={(e) => {
                          e.stopPropagation();
                          void vote(BOOT_PROJECT, card.id);
                        }}
                      >
                        👍 <span class="vote-count">{votes()[card.id] ?? 0}</span>
                      </button>
                    </article>
                  )}
                </For>
              </div>
              <Show when={!readOnly()}>
                <AddCard col={col} />
              </Show>
            </section>
          )}
        </For>
      </main>
      <Show when={showActivity()}>
        <ActivityPanel
          viewer={viewer}
          titleOf={titleOf}
          onOpenCard={(id) => setOpenId(id)}
          onClose={closeActivity}
        />
      </Show>
      <Show when={openId()}>
        <CardDetail
          project={BOOT_PROJECT}
          id={openId()!}
          onClose={() => setOpenId(null)}
          refreshSignal={() => detailTick()}
          viewer={viewer}
          titleOf={titleOf}
          readOnly={readOnly}
        />
      </Show>
    </Show>
  );
}

function AddCard(props: { col: string }) {
  const [text, setText] = createSignal("");

  const submit = async (e: Event) => {
    e.preventDefault();
    const title = text().trim();
    if (!title) return;
    // The new card arrives via SSE; no manual refresh needed.
    await addCard(BOOT_PROJECT, props.col, title);
    setText("");
  };

  return (
    <form class="add-card" onSubmit={submit}>
      <input
        type="text"
        placeholder="Add a card…"
        value={text()}
        onInput={(e) => setText(e.currentTarget.value)}
      />
      <button type="submit">+</button>
    </form>
  );
}
