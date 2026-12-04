import { createEffect, createMemo, createSignal, onMount, For, Show } from "solid-js";
import { createStore, reconcile } from "solid-js/store";
import {
  getBoard,
  cleanLeftovers,
  addCard,
  patchCard,
  flushPendingEdits,
  connectPeer,
  newBoard,
  watch,
  storageSupported,
  auth,
  meshStatus,
  onMeshStatus,
  historyEvents,
  knownTitles,
  listQuarantine,
  restoreQuarantine,
  boardId,
  readVotes,
  vote,
  listProjects,
  createProject,
  renameProject,
  getAllBoards,
  isEventLogPath,
  migrateRootBoard,
  hasRootBoard,
  migrationMessage,
  parseView,
  viewSearch,
  cardKey,
  unionColumns,
  slugifyProjectName,
  isValidProjectSlug,
  projectColor,
  UNGROOMED,
  allTags,
  matchesTagFilter,
  type View,
  type ProjectInfo,
  type AccessMode,
  type AuthState,
  type PendingRequest,
  type Member,
  type Card,
  type MeshStatus,
  type Viewer,
} from "./api.ts";
import { restoreMessage } from "./quarantine.ts";
import { saveDeviceName, savedDeviceName } from "./deviceName.ts";
import { isCanvasPath } from "./canvas.ts";
import { CardDetail } from "./CardDetail.tsx";
import { ActivityPanel } from "./ActivityPanel.tsx";

/** A card, tagged with the project (board) it came from and a cross-board-unique key. */
type ProjCard = Card & { project: string; key: string };

export function App() {
  const [board, setBoard] = createStore<{
    title: string;
    columns: string[];
    colsOf: Record<string, string[]>;
    cards: ProjCard[];
    leftovers: { project: string; id: string }[];
    loaded: boolean;
  }>({ title: "", columns: [], colsOf: {}, cards: [], leftovers: [], loaded: false });

  const [open, setOpen] = createSignal<{ project: string; id: string } | null>(null);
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
      locked: false, device: "", authorized: false, isAuthor: false, author: "", requested: false, myRequest: null, canRead: true,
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
  // The display name our access request is signed with (shown to the owner, like the CLI's --name).
  const [requestName, setRequestName] = createSignal(savedDeviceName());
  const askForAccess = () => { saveDeviceName(requestName().trim()); auth.requestAccess(requestName()); refreshAuth(); };
  // Before asking: the name field and the ask button. After: waiting, with the safety code to
  // compare with the one the owner sees (`riftpipe requests`, or the owner's inbox).
  const AskOrWaiting = (p: { askClass: string; askLabel: string; what: string }) => (
    <Show
      when={!authState().requested}
      fallback={
        <span class="auth-hint request-waiting">
          ✓ {p.what} requested — waiting for the owner to approve · safety code{" "}
          <b class="my-safety">{authState().myRequest?.safety}</b>
          <Show when={authState().myRequest?.name}>{(n) => <> as “<span class="my-request-name">{n()}</span>”</>}</Show>
          {" "}— the owner should see the same code
        </span>
      }
    >
      <input
        class="ask-name"
        type="text"
        maxlength="64"
        placeholder="your name or device"
        aria-label="Name shown to the board owner"
        value={requestName()}
        onInput={(e) => setRequestName(e.currentTarget.value)}
      />
      <button class={p.askClass} onClick={askForAccess}>{p.askLabel}</button>
    </Show>
  );
  const approve = (device: string) => { auth.grantDevice(device); refreshAuth(); };
  const revoke = (device: string) => { auth.revokeDevice(device); refreshAuth(); };
  // A non-member of a claimed board (a Viewer-board link-holder, or no access at all on a
  // Restricted one): the board and the card drawer are read-only (the lib wouldn't send
  // its edits anyway).
  const readOnly = () => authState().locked && !authState().canWrite;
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
  // Drag-and-drop: which card is being dragged (by key), and which column is hovered.
  const [draggedId, setDraggedId] = createSignal<string | null>(null);
  const [dragOverCol, setDragOverCol] = createSignal<string | null>(null);
  // The board-wide Activity panel, and this device's id (for "You" labels).
  const [showActivity, setShowActivity] = createSignal(false);
  const [myId, setMyId] = createSignal("");
  // Files a pre-board-scoping version left in the quarantine (.legacy-root/): listed in a small
  // "Recovered files" panel; restoring moves them into the board tree, where an old root board
  // becomes its own project.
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
    const b = boardId();
    let restored: string[] | null = null;
    let error: string | undefined;
    try {
      restored = await restoreQuarantine(paths);
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    }
    let remaining = quarantine();
    try { remaining = await listQuarantine(); setQuarantine(remaining); } catch { /* storage unavailable */ }
    setQuarantineMsg(restoreMessage({ requested: paths, restored, remaining, error, boardChanged: boardId() !== b }));
    void refresh();
  };

  // Board reloads so far — exposed for e2e to prove events/* changes don't
  // trigger them.
  let refreshCount = 0;

  // An old single board at the tree root (an old version's tree, a quarantine restore, an
  // old-version peer) is never moved automatically: a stale copy would overwrite what another
  // device already moved. Once this page is connected and knows its access, a banner offers
  // the move; the user runs it (`migrateRootBoard` skips anything a project already has).
  const [rootBoard, setRootBoard] = createSignal(false);
  // Connected, with the auth state read since: whether this device may write is known.
  const [live, setLive] = createSignal(false);
  const [migrating, setMigrating] = createSignal(false);
  const [migrateMsg, setMigrateMsg] = createSignal("");
  const refreshRootBoard = async () => {
    try { setRootBoard(await hasRootBoard()); } catch { /* storage unavailable */ }
  };
  const moveRootBoard = async () => {
    if (readOnly() || migrating()) return;
    setMigrating(true);
    setMigrateMsg("");
    try {
      setMigrateMsg(migrationMessage(await migrateRootBoard()));
    } catch (e) {
      setMigrateMsg(`The old board couldn't be moved: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      setMigrating(false);
    }
    await refreshRootBoard();
    void refresh();
  };

  const [view, setView] = createSignal<View>(parseView(location.search));
  const [projects, setProjects] = createSignal<ProjectInfo[]>([]);
  /** The project the project view shows ("" in the All view). */
  const project = (): string => { const v = view(); return v.kind === "board" ? v.project : ""; };
  const projectExists = () => view().kind === "all" || projects().some((p) => p.slug === project());
  const projectTitle = (slug: string) => projects().find((p) => p.slug === slug)?.title ?? slug;
  /** All view of a tree with no project yet: the first-project form replaces the columns. */
  const noProjects = () => view().kind === "all" && board.loaded && projects().length === 0;
  // All view only: which projects' cards are hidden (checkbox filter).
  const [hiddenProjects, setHiddenProjects] = createSignal<string[]>([]);
  // The tag filter (both views): "" = any, "<tag>" = has it, "!<tag>" = doesn't.
  const [tagFilter, setTagFilter] = createSignal("");

  // Reload the whole board (cheap — it's local OPFS) and nudge an open card.
  let refreshSeq = 0;
  const refresh = async () => {
    const n = ++refreshSeq;
    try {
      refreshCount++;
      const list = await listProjects();
      const v = view();
      const boards = v.kind === "all"
        ? await getAllBoards(list)
        : list.some((p) => p.slug === v.project) ? [{ project: v.project, ...(await getBoard(v.project)) }] : [];
      const tallies = await Promise.all(boards.map((b) => readVotes(b.project)));
      if (n !== refreshSeq) return; // a newer refresh (or a view switch) superseded this one
      setProjects(list);
      setBoard("title", v.kind === "all" ? "All projects" : boards[0]?.title ?? v.project);
      setBoard("columns", reconcile(unionColumns(boards)));
      setBoard("colsOf", reconcile(Object.fromEntries(boards.map((b) => [b.project, b.columns]))));
      setBoard("cards", reconcile(boards.flatMap((b) => b.cards.map((c) => ({ ...c, project: b.project, key: cardKey(b.project, c.id) }))), { key: "key" }));
      setBoard("leftovers", reconcile(boards.flatMap((b) => b.leftovers.map((id) => ({ project: b.project, id })))));
      const vt: Record<string, number> = {};
      boards.forEach((b, i) => { for (const [id, k] of Object.entries(tallies[i])) vt[cardKey(b.project, id)] = k; });
      setVotes(vt);
      setBoard("loaded", true);
      if (open()) setDetailTick((x) => x + 1);
    } catch (_e) {
      // Transient once loaded — the next event retries. But if the very first
      // load fails, storage is broken: show no board + warning rather than an
      // eternal spinner.
      if (!board.loaded) {
        setBoard("title", "");
        setBoard("columns", reconcile([]));
        setBoard("colsOf", {});
        setBoard("cards", reconcile([], { key: "key" }));
        setBoard("loaded", true);
        setStorageBroken(true);
      }
    }
  };

  const navigate = (next: View) => {
    void flushPendingEdits();
    history.pushState(null, "", location.pathname + viewSearch(location.search, next) + location.hash);
    setView(next);
    setOpen(null);
    void refresh();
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
      // A root-board file is never shown: it only changes whether the old-board banner shows.
      if (path === "board.md" || path.startsWith("tickets/")) { void refreshRootBoard(); return; }
      // An in-tab board switch: the new tree may hold an old root board.
      if (path === "") void refreshRootBoard();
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
      setLive(false);
      // A board switch is coming: settle pending card.edit events on the board
      // they were typed on (they're dropped if it has already switched).
      await flushPendingEdits();
      let connected = false;
      try {
        connected = await connectPeer();
      } catch (_e) {
        // no peer / signaling unavailable — runs fine solo
      }
      lastHash = location.hash; // a host may have just set the hash; don't re-trigger
      refreshAuth();
      setLive(connected);
    };

    (async () => {
      await refresh();
      await refreshRootBoard();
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

    // Switching the route in another tab, or going back/forward in this one.
    window.addEventListener("popstate", () => { setView(parseView(location.search)); setOpen(null); void refresh(); });

    // Escape closes the Share dialog, else the Activity panel (not while a card
    // drawer is on top).
    window.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && showShare()) {
        setShowShare(false);
        return;
      }
      if (e.key === "Escape" && showActivity() && !open()) closeActivity();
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

  const cardsIn = (col: string): ProjCard[] =>
    board.cards
      .filter((c) => c.column === col && !(view().kind === "all" && hiddenProjects().includes(c.project)) && matchesTagFilter(c.tags, tagFilter()))
      .sort((a, b) => a.position - b.position || a.project.localeCompare(b.project));

  const toggleDone = async (card: ProjCard) => {
    if (readOnly()) return;
    // SSE round-trip (file write → watchFs → event) delivers the update.
    await patchCard(card.project, card.id, { done: !card.done });
  };

  // Drop a card into a column: move it (and append to the bottom of that column).
  const moveToColumn = async (key: string, col: string) => {
    if (readOnly()) return;
    const card = board.cards.find((c) => c.key === key);
    if (!card || card.column === col) return;
    if (!(board.colsOf[card.project] ?? []).includes(col)) {
      alert(`“${projectTitle(card.project)}” has no “${col}” column — the card stays in “${card.column}”.`);
      return;
    }
    const end = board.cards
      .filter((c) => c.project === card.project && c.column === col)
      .reduce((m, c) => Math.max(m, c.position), 0) + 1;
    await patchCard(card.project, card.id, { column: col, position: end });
  };

  /** Create project `name` (its slug derived from it), or open it when it already exists and
   *  `openExisting` is set. Navigates to it; alerts on an error. */
  const createAndOpen = async (name: string, openExisting: boolean) => {
    const title = name.trim();
    const slug = slugifyProjectName(title);
    if (!isValidProjectSlug(slug)) {
      alert(`“${title}” can't name a project folder — use letters or digits (not “events” or “tickets”).`);
      return;
    }
    try {
      if (!(openExisting && (await listProjects()).some((p) => p.slug === slug))) await createProject(slug, title);
      navigate({ kind: "board", project: slug });
    } catch (e) {
      if (openExisting && (await listProjects()).some((p) => p.slug === slug)) navigate({ kind: "board", project: slug });
      else alert(e instanceof Error ? e.message : String(e));
    }
  };
  const newProject = async () => {
    if (readOnly()) return;
    const name = prompt("New project name (its folder is derived from it, e.g. “My App” → my-app):");
    if (!name || !name.trim()) return;
    await createAndOpen(name, false);
  };
  const renameCurrent = async () => {
    if (readOnly() || view().kind !== "board") return;
    const name = prompt("Rename this board:", board.title);
    if (!name || !name.trim()) return;
    try { await renameProject(project(), name); } catch (e) { alert(e instanceof Error ? e.message : String(e)); }
    void refresh();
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
        <Show when={projects().length > 0 || view().kind === "board"}>
          <select
            class="project-select"
            title="Board"
            onChange={(e) => {
              const val = e.currentTarget.value;
              navigate(val === "all" ? { kind: "all" } : { kind: "board", project: val.slice(2) });
            }}
          >
            <option value="all" selected={view().kind === "all"}>All projects</option>
            <For each={projects()}>
              {(pr) => <option value={`p:${pr.slug}`} selected={view().kind === "board" && project() === pr.slug}>{pr.title}</option>}
            </For>
            <Show when={!projectExists()}>
              <option value={`p:${project()}`} selected>{project()} (not found)</option>
            </Show>
          </select>
        </Show>
        <Show when={mesh().state !== "idle"}>
          <span class={`mesh-status ${mesh().state}`} title="peer-to-peer connection">
            {meshLabel(mesh())}
          </span>
        </Show>
        <div class="topbar-actions">
          <Show when={!readOnly() && !noProjects()}>
            <button class="new-project" title="Create a new project board in this tree" onClick={() => void newProject()}>New project</button>
          </Show>
          <Show when={view().kind === "board" && projectExists() && !readOnly()}>
            <button class="rename-project" title="Rename this board (its folder name stays)" onClick={() => void renameCurrent()}>Rename</button>
          </Show>
          <button class="share-btn" title="Share this board and set who can open it" onClick={() => setShowShare(true)}>
            Share
          </button>
          <button
            ref={activityToggle}
            classList={{ "activity-toggle": true, active: showActivity() }}
            title={view().kind === "all" ? "History of every board" : "Board history"}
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
          <AskOrWaiting askClass="ask-btn" askLabel="Ask to join" what="access" />
          <Show when={canPasskey() && authState().passkeyHere}>
            <button class="passkey-link-btn" title="This is my board — join with my passkey (no approval needed)" onClick={linkPasskey}>🔑 Link with my passkey</button>
          </Show>
        </Show>
        <Show when={authState().locked && !authState().authorized && authState().access === "viewer"}>
          <span class="auth-status view-only">👁 View only · anyone with the link can view</span>
          <AskOrWaiting askClass="ask-edit-btn" askLabel="Ask to edit" what="edit access" />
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
            {(l) => (
              <div class="leftover">
                <span>
                  Deleted card <code>{l.id}</code> left files behind (someone edited them while it was
                  being deleted)<Show when={view().kind === "all"}> in {projectTitle(l.project)}</Show>.
                </span>
                <Show when={!readOnly()}>
                  <button
                    class="leftover-clean"
                    type="button"
                    onClick={() => void (async () => {
                      if (!confirm(`Remove the leftover files of deleted card ${l.id}? This syncs to everyone.`)) return;
                      await cleanLeftovers(l.project, l.id);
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
      <Show when={rootBoard() && live() && !readOnly() && !noAccess()}>
        <div class="root-board-banner">
          <span>An old single board was found — </span>
          <button type="button" class="migrate-root" disabled={migrating()} onClick={() => void moveRootBoard()}>
            Move it into a project
          </button>
        </div>
      </Show>
      <Show when={migrateMsg()}><p class="migrate-msg">{migrateMsg()}</p></Show>
      <Show when={showQuarantine() && quarantine().length > 0}>
        <div class="quarantine" id="quarantine-panel">
          <p class="quarantine-intro">
            These files are from an older version of this app, kept aside on this device only. They may
            belong to another board — restoring puts them back in the shared tree (it leaves this list)
            and syncs them to everyone here; an old board among them can then be moved into its own
            project.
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
      <Show when={noProjects() && !noAccess()}>
        <Show
          when={!readOnly()}
          fallback={<p class="first-project-note">No projects here yet. Projects shared with you appear here once they sync.</p>}
        >
          <form
            class="first-project"
            onSubmit={(e) => {
              e.preventDefault();
              const input = e.currentTarget.querySelector("input") as HTMLInputElement;
              void createAndOpen(input.value || "My Board", true);
            }}
          >
            <h2>Create your first board</h2>
            <p>Every board is a project in this tree. Projects shared with you appear here once they sync.</p>
            <input name="title" type="text" value="My Board" aria-label="Board name" />
            <button type="submit">Create board</button>
          </form>
        </Show>
      </Show>
      <Show when={!projectExists()}>
        <p class="project-missing">
          No project “{project()}” in this board tree (yet — it may still be syncing).{" "}
          <button type="button" class="show-all" onClick={() => navigate({ kind: "all" })}>Show all projects</button>
        </p>
      </Show>
      <Show when={view().kind === "all" && projects().length > 1}>
        <div class="project-filter">
          <For each={projects()}>
            {(pr) => (
              <label class="project-filter-item">
                <input
                  type="checkbox"
                  checked={!hiddenProjects().includes(pr.slug)}
                  onChange={(e) => setHiddenProjects(e.currentTarget.checked ? hiddenProjects().filter((s) => s !== pr.slug) : [...hiddenProjects(), pr.slug])}
                />
                <span class="project-tag" style={{ background: projectColor(pr.slug) }}>{pr.title}</span>
              </label>
            )}
          </For>
        </div>
      </Show>
      <Show when={projectExists() && (allTags(board.cards).length > 0 || tagFilter() !== "")}>
        <div class="tag-filter-bar">
          <label>Tag{" "}
            <select class="tag-filter" value={tagFilter()} onChange={(e) => setTagFilter(e.currentTarget.value)}>
              <option value="">any</option>
              <option value={`!${UNGROOMED}`}>groomed only (no #{UNGROOMED})</option>
              <For each={allTags(board.cards)}>{(t) => <option value={t}>#{t}</option>}</For>
            </select>
          </label>
        </div>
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
                const key = e.dataTransfer?.getData("text/plain") || draggedId();
                setDragOverCol(null);
                setDraggedId(null);
                if (key) moveToColumn(key, col);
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
                        dragging: draggedId() === card.key,
                      }}
                      draggable={!readOnly()}
                      onDragStart={(e) => {
                        setDraggedId(card.key);
                        e.dataTransfer?.setData("text/plain", card.key);
                        if (e.dataTransfer) e.dataTransfer.effectAllowed = "move";
                      }}
                      onDragEnd={() => {
                        setDraggedId(null);
                        setDragOverCol(null);
                      }}
                    >
                      <Show when={view().kind === "all"}>
                        <div class="card-project">
                          <span class="project-tag" style={{ background: projectColor(card.project) }} title={card.project}>{projectTitle(card.project)}</span>
                        </div>
                      </Show>
                      <input
                        type="checkbox"
                        checked={card.done}
                        disabled={readOnly()}
                        onChange={() => toggleDone(card)}
                      />
                      <span
                        class="title title-link"
                        onClick={() => setOpen({ project: card.project, id: card.id })}
                      >
                        {card.title}
                      </span>
                      <button
                        class="vote-btn"
                        type="button"
                        title="Vote — synced as an append-only log"
                        onClick={(e) => {
                          e.stopPropagation();
                          void vote(card.project, card.id);
                        }}
                      >
                        👍 <span class="vote-count">{votes()[card.key] ?? 0}</span>
                      </button>
                      <Show when={card.tags.length > 0}>
                        <div class="card-tags">
                          <For each={card.tags}>{(t) => <span classList={{ "tag-chip": true, ungroomed: t === UNGROOMED }}>#{t}</span>}</For>
                        </div>
                      </Show>
                    </article>
                  )}
                </For>
              </div>
              <Show when={!readOnly()}>
                <AddCard col={col} project={view().kind === "all" ? null : project()} choices={() => projects().filter((pr) => (board.colsOf[pr.slug] ?? []).includes(col))} />
              </Show>
            </section>
          )}
        </For>
      </main>
      <Show when={showActivity()}>
        <ActivityPanel
          viewer={viewer}
          titleOf={titleOf}
          view={view}
          projectTitle={projectTitle}
          onOpenCard={(p, id) => setOpen({ project: p, id })}
          onClose={closeActivity}
        />
      </Show>
      <Show when={open()}>
        <CardDetail
          project={open()!.project}
          id={open()!.id}
          onClose={() => setOpen(null)}
          refreshSignal={() => detailTick()}
          viewer={viewer}
          titleOf={titleOf}
          readOnly={readOnly}
        />
      </Show>
    </Show>
  );
}

function AddCard(props: { col: string; project: string | null; choices: () => ProjectInfo[] }) {
  const [text, setText] = createSignal("");
  const [pick, setPick] = createSignal(""); // "" = not chosen yet; else "p:<slug>"
  // A picked project that no longer has this column (its board.md changed) is un-picked.
  createEffect(() => {
    const p = pick();
    if (p && !props.choices().some((c) => `p:${c.slug}` === p)) setPick("");
  });
  /** The chosen project: the view's, the picked one, or the only one that has this column. */
  const target = (): string | null => {
    if (props.project !== null) return props.project;
    if (pick()) return pick().slice(2);
    const c = props.choices();
    return c.length === 1 ? c[0].slug : null;
  };

  const submit = async (e: Event) => {
    e.preventDefault();
    const title = text().trim();
    const t = target();
    if (!title || t === null) return; // All view: the required <select> blocks this anyway
    // The new card arrives via SSE; no manual refresh needed.
    await addCard(t, props.col, title);
    setText("");
  };

  return (
    <form class="add-card" onSubmit={submit}>
      <Show when={props.project === null}>
        <select class="add-card-project" required value={target() ? `p:${target()}` : ""} onChange={(e) => setPick(e.currentTarget.value)}>
          <option value="" disabled>Project…</option>
          <For each={props.choices()}>{(pr) => <option value={`p:${pr.slug}`}>{pr.title}</option>}</For>
        </select>
      </Show>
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
