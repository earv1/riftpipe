import { createEffect, createMemo, createSignal, onCleanup, onMount, untrack, For, Show } from "solid-js";
import { createStore, reconcile } from "solid-js/store";
import {
  cleanLeftovers,
  addCard,
  patchCard,
  flushPendingEdits,
  connectPeer,
  startNewBoard,
  loadSiteConfig,
  hostsOwnBoard,
  transport,
  watch,
  storageSupported,
  auth,
  meshStatus,
  onMeshStatus,
  meshCaughtUpTopic,
  meshCatchUpHeldTopic,
  onMeshCaughtUp,
  onMeshCatchUpHold,
  historyEvents,
  historyNow,
  startHistory,
  knownTitles,
  lastChangeByCard,
  staleness,
  absoluteTime,
  relativeTime,
  listQuarantine,
  restoreQuarantine,
  boardId,
  getAllBoards,
  loadBoard,
  patchBoard,
  cardsToReread,
  boardColumnsReady,
  type LoadedBoard,
  type LoadedColumns,
  type ProjectBoard,
  boardName,
  backfillBoardName,
  renameBoard,
  initBoard,
  addColumn,
  renameColumn,
  moveColumn,
  removeColumn,
  setBoards,
  linkTopic,
  ready,
  isEventLogPath,
  parseView,
  viewSearch,
  parseCardParam,
  cardSearch,
  boardInviteLink,
  cardShareLink,
  linkFingerprint,
  withoutFingerprint,
  BOARD_FP_PARAM,
  cardKey,
  unionColumns,
  projectHue,
  UNGROOMED,
  allTags,
  assigneeChoices,
  type View,
  type CardRef,
  type ProjectInfo,
  type AccessMode,
  type AuthState,
  type PendingRequest,
  type Member,
  type Card,
  type MeshStatus,
  type Viewer,
  archiveDone,
  isDoneColumn,
  isArchived,
} from "./api.ts";
import { archiveSearch, parseArchiveParam } from "./archive.ts";
import { boardFilterStatus, matchesBoardSearch } from "./boardSearch.ts";
import { placeLostCards } from "./columnEdit.ts";
import {
  columnFilterLabel,
  filterSearch,
  FILTER_URL_MS,
  isFilterActive,
  matchesTags,
  NO_FILTER,
  parseFilterParams,
  tagChoice,
  type ViewFilter,
  withBoardHidden,
  withColumnHidden,
  withTag,
} from "./viewFilter.ts";
import { isChanged, lastChangeByOthers, loadSeen, markSeen, readSeen, reviewCount, saveSeen, seenKey, tabTitle, type SeenState } from "./seen.ts";
import { isDoingColumn, lastActivity, notAfter } from "./worker.ts";
import { findPos, isDir, isTypingTarget, neighbourColumn, newCardColumn, SHORTCUTS, SHORTCUTS_LAYOUT_NOTE, shortcutFor, stepFocus, type ShortcutAction } from "./shortcuts.ts";
import { ArchivePage } from "./ArchivePage.tsx";
import { restoreMessage } from "./quarantine.ts";
import { saveDeviceName, savedDeviceName } from "./deviceName.ts";
import { isCanvasPath } from "./canvas.ts";
import { CardDetail } from "./CardDetail.tsx";
import { ActivityPanel } from "./ActivityPanel.tsx";
import { SubtaskProgressBar } from "./SubtaskProgress.tsx";
import {
  addEntry,
  boardFingerprint,
  BOARD_LIST_KEY,
  byTopic,
  bySlug,
  emptyList,
  freeSlug,
  linkedBoard,
  loadList,
  migrateList,
  proposedSlug,
  saveList,
  setLast,
  slugifyBoardName,
  sortedEntries,
  updateEntry,
  type BoardList,
} from "./boardList.ts";
import { secretKV, secretSetPersisted } from "./fs.ts";
import { measured } from "./perfTrace.ts";
import { boardReload } from "./boardReload.ts";
import { cleanBoardName } from "./boardName.ts";
import { applyTheme, parseThemeChoice, THEME_KEY, THEMES, type ThemeChoice } from "./themes.ts";

/** A card, tagged with the board (`project` = its slug) it came from and a cross-board-unique
 *  key. `readonly`: another board's card, read from its local copy (only the live board is
 *  open for changes). */
/** A card as the board shows it; `lostColumn`: the column its row holds, gone from its board (`placeLostCards`). */
type ProjCard = Card & { project: string; key: string; readonly: boolean; lostColumn?: string };

/** The ws transport's live board: a signaling room, not on the board list. */
const WS_BOARD = "board";

/** A request to the Add-board dialog: a link and a label to start from; `resolve` (startup: a
 *  route-bound invite) gets the added slug, or null when the dialog is abandoned. */
type AddBoardRequest = { link: string; slug: string; error?: string; resolve?: (slug: string | null) => void; isCurrent?: () => boolean };

type BoardRoute = { key: string; pending: boolean };

/** Route identity ignores view filters but keeps the invite or room and every fingerprint value. */
function boardRouteKey(href: string): string {
  const { origin, pathname, hash, searchParams } = new URL(href);
  const params = ["b", "view", BOARD_FP_PARAM, "card", "archive", "transport", "discovery", "pkarr"];
  return JSON.stringify([origin, pathname, hash, ...params.map((name) => searchParams.getAll(name))]);
}

type BoardLinkNotice =
  | { kind: "missing"; slug: string | null; clash: boolean }
  | { kind: "ambiguous"; candidates: { slug: string; label: string }[] }
  | { kind: "invalid" };

function boardLinkNoticeText(notice: BoardLinkNotice) {
  if (notice.kind === "invalid") {
    return "This card link has an invalid board fingerprint. Ask the sender for a new card link.";
  }
  if (notice.kind === "ambiguous") {
    return <>This card link is ambiguous: its fingerprint matches {notice.candidates.map((b) => b.label).join(", ")}. Choose the intended board from the board list.</>;
  }
  if (notice.slug === null) return "You don't have this link's board on this device. Ask its owner for an invite.";
  const slug = <b class="missing-board-slug">{notice.slug}</b>;
  return notice.clash
    ? <>You don't have this link's board on this device: your board {slug} is a different one. Ask its owner for an invite.</>
    : <>You don't have board {slug} on this device. Ask its owner for an invite.</>;
}

/** The drag data type of a column's title (column reorder), apart from a card's `text/plain` key. */
const COLUMN_DRAG_TYPE = "application/x-riftboard-column";

/** Close `<details>` menu `menu`, the focus back on its summary. */
function closeMenu(menu: HTMLDetailsElement): void {
  menu.open = false;
  menu.querySelector("summary")?.focus();
}

/** Close the `<details>` menu the clicked element sits in, the focus back on its summary. */
function closeDetails(e: Event): void {
  const menu = (e.currentTarget as HTMLElement | null)?.closest("details");
  if (menu) closeMenu(menu);
}

/** A `<details>` menu's keydown: Esc closes it, the focus back on its summary (and nothing else sees the Esc). */
function menuKeyDown(e: KeyboardEvent & { currentTarget: HTMLDetailsElement }): void {
  if (e.key !== "Escape" || !e.currentTarget.open) return;
  e.preventDefault();
  e.stopPropagation();
  closeMenu(e.currentTarget);
}

/** A `<details>` menu's focusout: the focus went outside it, so it closes (one menu open at a time). Its list
 *  has tabindex -1, so a click inside it keeps the focus inside. */
function menuFocusOut(e: FocusEvent & { currentTarget: HTMLDetailsElement }): void {
  const to = e.relatedTarget;
  if (to instanceof Node && e.currentTarget.contains(to)) return;
  e.currentTarget.open = false;
}

export function App() {
  // The ws transport (native bridge) puts a signaling room in the hash, and every URL the app
  // writes keeps it. In iroh mode a hash is a board link (its secret) on its way out of the
  // address bar: a URL the app writes never copies it.
  const wsMode = transport() === "ws";
  const keptHash = () => (wsMode ? location.hash : "");
  const hasIncomingInvite = () => !wsMode && location.hash !== "";
  // The view filter (`viewFilter.ts`): the search text, wanted and excluded tags, hidden columns and (All view)
  // hidden boards. It lives in the URL next to `b` and `card` (q, tag, notag, hide, hideboard), so a bookmark or
  // a link opens the same view. A change rewrites the current history entry; typing in the search box waits
  // for a pause first.
  const [viewFilter, setViewFilter] = createSignal<ViewFilter>(parseFilterParams(location.search));
  let filterUrlTimer: ReturnType<typeof setTimeout> | undefined;
  /** Write the filter into the URL now, rewriting the current history entry. */
  const writeFilterUrl = () => {
    clearTimeout(filterUrlTimer);
    filterUrlTimer = undefined;
    if (hasIncomingInvite()) return; // The route will include the filter when it strips the invite.
    const search = filterSearch(location.search, viewFilter());
    if (search !== location.search) history.replaceState(null, "", location.pathname + search + keptHash());
  };
  /** A write still waiting for a pause in typing lands now, before a new history entry copies the URL. */
  const flushFilterUrl = () => {
    if (filterUrlTimer !== undefined) writeFilterUrl();
  };
  /** Show filter `next` and put it in the URL; `typing` (the search box) waits FILTER_URL_MS for a pause. */
  const updateFilter = (next: ViewFilter, typing = false) => {
    setViewFilter(next);
    clearTimeout(filterUrlTimer);
    filterUrlTimer = undefined;
    if (typing) filterUrlTimer = setTimeout(writeFilterUrl, FILTER_URL_MS);
    else writeFilterUrl();
  };
  /** Show the filter the URL holds (startup, Back/Forward, a switch); a write still waiting is dropped. */
  const filterFromUrl = () => {
    clearTimeout(filterUrlTimer);
    filterUrlTimer = undefined;
    setViewFilter(parseFilterParams(location.search));
  };
  /** The board search's text (`matchesBoardSearch`). */
  const boardQuery = () => viewFilter().query;
  const [theme, setThemeSig] = createSignal<ThemeChoice>(parseThemeChoice(localStorage.getItem(THEME_KEY)));
  const setTheme = (c: ThemeChoice) => { setThemeSig(c); localStorage.setItem(THEME_KEY, c); applyTheme(c, document.documentElement); };
  const [board, setBoard] = createStore<{
    title: string;
    columns: string[];
    colsOf: Record<string, string[]>;
    /** Each shown board's GitHub repo (board.md's `repo:`), or null. */
    repoOf: Record<string, string | null>;
    cards: ProjCard[];
    leftovers: { project: string; id: string }[];
    archived: number;
    liveColumns: LoadedColumns | null;
    loaded: boolean;
  }>({ title: "", columns: [], colsOf: {}, repoOf: {}, cards: [], leftovers: [], archived: 0, liveColumns: null, loaded: false });

  const [open, setOpen] = createSignal<CardRef | null>(null);
  /** `open()`, changing only when another card (or none) is open: the key of the card view. */
  const openCard = createMemo(() => open(), null, {
    equals: (a, b) => a === b || (a !== null && b !== null && a.project === b.project && a.id === b.id),
  });
  // The URL's `card`, waiting for the live board to list it (on a fresh tab its cards sync in
  // after the connect). Any card opened or closed, or a board switch, drops the wait.
  let pendingCard: { card: CardRef; route: BoardRoute } | null = null;
  /** Show card `c` (null: close the drawer) and name it in the URL's `card` param: opening one is
   *  a new history entry (Back closes it); switching cards, closing, or `replace` rewrite the
   *  current entry. */
  const showCard = (c: CardRef | null, replace = false) => {
    const push = c !== null && open() === null && !replace;
    if (!push && hasIncomingInvite()) return;
    flushFilterUrl();
    pendingCard = null;
    setOpen(c);
    const search = filterSearch(cardSearch(location.search, c), viewFilter());
    if (search === location.search) return;
    const url = location.pathname + search + keptHash();
    if (push) history.pushState(null, "", url);
    else history.replaceState(null, "", url);
  };
  // The archive page (`archive=1` in the URL): replaces the columns of the board view.
  const [archiveOpen, setArchiveOpen] = createSignal(parseArchiveParam(location.search));
  const archiveUrl = (open: boolean) => {
    const search = filterSearch(archiveSearch(cardSearch(location.search, null), open), viewFilter());
    return location.pathname + search + keptHash();
  };
  /** Open (a new history entry) or close (rewrites the entry) the archive page; closes the drawer. */
  const showArchive = (open: boolean) => {
    if (open === archiveOpen() || (!open && hasIncomingInvite())) return;
    flushFilterUrl();
    setOpen(null);
    pendingCard = null;
    setArchiveOpen(open);
    const url = archiveUrl(open);
    if (open) history.pushState(null, "", url);
    else history.replaceState(null, "", url);
  };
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
  const [authError, setAuthError] = createSignal("");
  const [removing, setRemoving] = createSignal<ReadonlySet<string>>(new Set());
  const authAction = async (change: () => Promise<boolean>) => {
    setAuthError("");
    try {
      const ok = await change();
      refreshAuth();
      return ok;
    } catch (error) {
      setAuthError(error instanceof Error ? error.message : String(error));
      return false;
    }
  };
  const lock = () => authAction(auth.lockBoard);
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
  const approve = (device: string) => authAction(() => auth.grantDevice(device));
  const revoke = async (device: string) => {
    if (removing().has(device)) return;
    setRemoving((current) => new Set([...current, device]));
    try {
      await authAction(() => auth.revokeDevice(device));
    } finally {
      setRemoving((current) => new Set([...current].filter((id) => id !== device)));
    }
  };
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
  const setAccess = (m: AccessMode) => authAction(() => auth.setAccess(m));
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
  // Column reorder: which column's title is being dragged (board view, `columnEdit.ts`).
  const [draggedCol, setDraggedCol] = createSignal<string | null>(null);
  // The board-wide Activity panel, and this device's id (for "You" labels).
  const [showActivity, setShowActivity] = createSignal(false);
  // The keyboard shortcuts' help (`?`, or the top bar's ? button).
  const [showHelp, setShowHelp] = createSignal(false);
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

  // ── The board list (this browser's, never synced) and the one live board ──
  // The live board is the one the page connected to (`liveLink`, from the list): the wasm's active
  // tree holds its files at the root. Every other board on the list is read from its local copy,
  // read-only. The address bar names a board by its slug (`?b=`) and never holds its link (the
  // board's secret): a link arriving in the hash (a first join, an invite) is stored, then dropped
  // from the URL. The ws transport (native bridge) puts a signaling room in the hash, not a link:
  // no list, one unlisted board, and the hash stays.
  const [boardList, setBoardList] = createSignal<BoardList>(emptyList());
  // Read after the preceding write commits, so a failed save doesn't leave a board that looks
  // joined in this tab, and a background update can't overwrite a still-pending first join.
  let boardListWrite = Promise.resolve();
  const updateBoards = (f: (l: BoardList) => BoardList): Promise<void> => {
    const write = boardListWrite.then(async () => {
      const next = f(loadList(secretKV()));
      await saveList({ setItem: secretSetPersisted }, next);
      setBoardList(next);
    });
    boardListWrite = write.catch((e) => console.warn("couldn't save the board list on this device:", e));
    return write;
  };
  const [liveBoard, setLiveBoard] = createSignal<{ slug: string; topic: string } | null>(null);
  let historyStarted = false;
  setBoards(liveBoard, (slug) => bySlug(boardList(), slug)?.topic ?? null);
  /** No board on this browser yet: the first-board page replaces the columns. */
  const [needFirstBoard, setNeedFirstBoard] = createSignal(false);
  /** Whether this site starts new boards (config.json, siteConfig.ts). Off until it's read, so a join-only
   *  site never flashes New board. */
  const [newBoards, setNewBoards] = createSignal(false);
  /** Startup couldn't open this browser's own (pre-upgrade) board. */
  const [startError, setStartError] = createSignal("");
  const [boardLinkNotice, setBoardLinkNotice] = createSignal<BoardLinkNotice | null>(null);
  // Boards whose riftpipe-board.toml this session already backfilled (or found present).
  const backfilled = new Set<string>();

  const [view, setView] = createSignal<View>(parseView(location.search) ?? { kind: "board", project: "" });
  /** The switcher's boards, by name: `{slug, title}`. */
  const projects = createMemo<ProjectInfo[]>(() =>
    sortedEntries(boardList()).map((e) => ({ slug: e.slug, title: e.name ?? e.slug }))
  );
  /** The board the board view shows ("" in the All view). */
  const project = (): string => { const v = view(); return v.kind === "board" ? v.project : ""; };
  const projectTitle = (slug: string) => projects().find((p) => p.slug === slug)?.title ?? slug;
  const boardPickerLabel = (board: ProjectInfo) => {
    const notice = boardLinkNotice();
    return (notice?.kind === "ambiguous" ? notice.candidates.find((b) => b.slug === board.slug)?.label : null) ?? board.title;
  };
  /** Listed board `slug`'s fingerprint (what its card links carry as `fp=`), or null when it isn't listed. */
  const fingerprintOf = (slug: string): string | null => {
    const e = bySlug(boardList(), slug);
    return e ? boardFingerprint(e.topic) : null;
  };
  const liveName = () => { const lv = liveBoard(); return lv ? projectTitle(lv.slug) : ""; };
  // Paint early cards with fallback columns, but wait until we have the real columns or
  // catch-up has confirmed that this legacy board can use its defaults.
  const columnsSynced = () => {
    const lv = liveBoard();
    return liveReady() && lv !== null
      && boardColumnsReady(board.liveColumns, lv.topic, wsMode || bySlug(boardList(), lv.slug)?.hosted === true);
  };
  const waitingForColumns = createMemo(() => {
    const topic = liveBoard()?.topic;
    return topic !== undefined && liveReady() && board.liveColumns?.topic === topic && !columnsSynced() && !noAccess() ? topic : null;
  });
  const [columnSyncWarningTopic, setColumnSyncWarningTopic] = createSignal<string | null>(null);
  const [recoveryHeldTopic, setRecoveryHeldTopic] = createSignal<string>();
  createEffect(() => {
    const topic = waitingForColumns();
    setColumnSyncWarningTopic(null);
    if (topic === null) return;
    const timer = setTimeout(() => setColumnSyncWarningTopic(topic), 3_000);
    onCleanup(() => clearTimeout(timer));
  });
  // The board search's box (both views; its text is the view filter's query). `/` focuses it, Esc clears it.
  let boardSearchInput: HTMLInputElement | undefined;

  // Reload the board and nudge an open card (`boardReload.ts`): after a change, only the changed
  // cards' files are reread and patched into the board the last reload read; a full reload when
  // the board opens, the view changes, a user action asks for one, or a change can't be patched
  // (board.md, the board's name, the All view). Nothing is read before a board is live: reading
  // the tree with no link would mint a board secret.
  /** What one reload read: the boards to show (the live one, or every one in the All view), the
   *  live board's name, and (board view) the live board as `patchBoard` patches it. */
  type Reloaded = { boards: ProjectBoard[]; live: LoadedBoard | null; name: string | null; caughtUp: boolean };
  const reload = boardReload<[{ slug: string; topic: string }, View], Reloaded>({
    scope: () => {
      const lv = liveBoard();
      return lv === null || !liveReady() ? null : [lv, view()];
    },
    load: async ([lv, v]) => {
      // Only a load that starts after catch-up can confirm board.md is still absent.
      const caughtUp = !wsMode && meshCaughtUpTopic() === lv.topic;
      const [live, name] = await Promise.all([v.kind === "all" ? null : loadBoard(lv.slug), boardName(lv.slug)]);
      const boards = live === null
        ? await getAllBoards(wsMode ? [{ slug: lv.slug, title: lv.slug }] : projects())
        : [{ project: lv.slug, ...live.board }];
      return { boards, live, name, caughtUp };
    },
    patch: async ([lv], prev, paths) => {
      const ids = prev.live === null ? null : cardsToReread(prev.live, paths);
      if (prev.live === null || ids === null) return null;
      const live = await patchBoard(lv.slug, prev.live, ids);
      return { ...prev, boards: [{ project: lv.slug, ...live.board }], live };
    },
    paint: async ([lv, v], { boards, name, caughtUp }) => {
      setBoard("title", v.kind === "all" ? "All boards" : name ?? boards[0]?.title ?? lv.slug);
      setBoard("columns", reconcile(unionColumns(boards)));
      setBoard("colsOf", reconcile(Object.fromEntries(boards.map((b) => [b.project, b.columns]))));
      setBoard("repoOf", reconcile(Object.fromEntries(boards.map((b) => [b.project, b.repo]))));
      setBoard(
        "cards",
        reconcile(
          boards.flatMap((b) => placeLostCards(b.cards, b.columns).map((c) => ({ ...c, project: b.project, key: cardKey(b.project, c.id), readonly: b.project !== lv.slug }))),
          { key: "key" },
        ),
      );
      setBoard("leftovers", reconcile(boards.filter((b) => b.project === lv.slug).flatMap((b) => b.leftovers.map((id) => ({ project: b.project, id })))));
      setBoard("archived", v.kind === "board" ? (boards[0]?.archived ?? 0) : 0);
      setBoard("liveColumns", { topic: lv.topic, hasBoardMd: boards.find((b) => b.project === lv.slug)?.hasBoardMd ?? false, caughtUp });
      setBoard("loaded", true);
      // The tiles' staleness reads the history store: start it once a board has painted (not
      // before one is live: reading the log would open a tree).
      if (!historyStarted) {
        historyStarted = true;
        requestAnimationFrame(() => setTimeout(startHistory, 0));
      }
      if (open()) setDetailTick((x) => x + 1);
      const waiting = pendingCard;
      if (waiting !== null && isCurrentRoute(waiting.route) && !noAccess()) {
        const { card } = waiting;
        if (board.cards.some((c) => c.key === cardKey(card.project, card.id) && !c.readonly)) {
          pendingCard = null;
          setOpen(card);
        } else if (card.project === lv.slug) {
          // A link to an archived card: the board doesn't list it; open it (read-only) if the archive does.
          void isArchived(card.project, card.id).then((a) => {
            if (a && pendingCard === waiting && isCurrentRoute(waiting.route)) {
              pendingCard = null;
              setOpen(card);
            }
          });
        }
      }
      if (!wsMode && name !== null && name !== bySlug(boardList(), lv.slug)?.name) {
        void updateBoards((l) => updateEntry(l, lv.slug, { name }));
      }
      // A board without riftpipe-board.toml gets one from board.md's title (once its access is known).
      if (name !== null && liveReady() && !readOnly() && !backfilled.has(lv.slug)) {
        backfilled.add(lv.slug);
        try { await backfillBoardName(lv.slug); } catch { /* the board's access changed — next session */ }
      }
    },
    failed: () => {
      // Transient once loaded — the next event retries. But if the very first
      // load fails, storage is broken: show no board + warning rather than an
      // eternal spinner.
      if (!board.loaded) {
        setBoard("title", "");
        setBoard("columns", reconcile([]));
        setBoard("colsOf", {});
        setBoard("repoOf", {});
        setBoard("cards", reconcile([], { key: "key" }));
        setBoard("loaded", true);
        setStorageBroken(true);
      }
    },
  });
  /** Reload the whole board. */
  const refresh = () => reload.full();

  const navigate = (next: View) => {
    void flushPendingEdits();
    setBoardLinkNotice(null);
    flushFilterUrl();
    history.pushState(null, "", location.pathname + filterSearch(archiveSearch(cardSearch(viewSearch(location.search, next), null), false), NO_FILTER) + keptHash());
    filterFromUrl(); // another view starts unfiltered; Back brings this one's filter back
    setView(next);
    setArchiveOpen(false);
    setOpen(null);
    pendingCard = null;
    void refresh();
  };

  // Board changes (a route, a switch, a new board) run one at a time: a Back pressed while a
  // switch still connects waits for it, so neither connects to the other's board.
  let boardChain: Promise<unknown> = Promise.resolve();
  const inBoardOrder = <T,>(fn: () => Promise<T>): Promise<T> => {
    const run = boardChain.then(fn);
    boardChain = run.catch((e) => console.warn("couldn't open the board:", e));
    return run;
  };

  let currentRoute: BoardRoute | null = null;
  const isCurrentRoute = (route: BoardRoute) => currentRoute === route && boardRouteKey(location.href) === route.key;
  const replaceRouteUrl = (route: BoardRoute, url: string) => {
    history.replaceState(null, "", url);
    route.key = boardRouteKey(location.href); // This attempt's own rewrite, not a new navigation.
  };

  // Connect P2P to the live board by its link. Merges arrive via `watch`.
  /** The live board's link: the one it connected with, or the ticket this browser hosts it on.
   *  Null before the first connect. The Share dialog's invite is built from it. */
  const [liveLink, setLiveLink] = createSignal<string | null>(null);
  /** Connected, with the auth state read since: whether this device may write is known. */
  const [liveReady, setLiveReady] = createSignal(false);
  createEffect(() => {
    const live = liveBoard();
    const connected = liveReady();
    setRecoveryHeldTopic(live && connected ? meshCatchUpHeldTopic() : undefined);
  });
  /** Connect to the board `link` names ("": this browser hosts — its own board, or a fresh one
   *  after `startNewBoard`). Nothing reads the tree before the first connect: until it enters a
   *  board, the wasm would look for a link in the URL, which no longer has one. */
  const connect = async (link: string): Promise<{ connected: boolean; hostTicket: string | null } | null> => {
    if (link === liveLink()) return null; // the board is already live
    setLiveLink(link);
    setLiveReady(false);
    // A board switch is coming: settle pending card.edit events on the board
    // they were typed on (they're dropped if it has already switched).
    await flushPendingEdits();
    let res = { connected: false, hostTicket: null as string | null };
    try {
      res = await measured("open:connect", () => connectPeer(link));
    } catch (_e) {
      // no peer / signaling unavailable — runs fine solo
    }
    // A host answers on its own ticket: that is the board's link now.
    if (res.hostTicket && liveLink() === link) setLiveLink(res.hostTicket);
    refreshAuth();
    return res;
  };

  /** A board this browser hosts got its relay address after the connect handed out a link
   *  without one (`riftpipe:host-ticket`): `ticket` replaces the live link and the listed one,
   *  if it is still the live board's. */
  const adoptHostTicket = async (ticket: string) => {
    const link = liveLink();
    if (!link || link === ticket) return;
    const [was, now] = [await linkTopic(link), await linkTopic(ticket)];
    if (was === null || was !== now || liveLink() !== link) return;
    setLiveLink(ticket);
    const lv = liveBoard();
    if (lv !== null && lv.topic === now && bySlug(loadList(secretKV()), lv.slug)?.hosted) {
      void updateBoards((l) => updateEntry(l, lv.slug, { link: ticket }));
    }
  };

  /** Make listed board `slug` live over `link`: connect, note what the connect learned (a host's
   *  ticket), remember it as the last board, and show it. */
  const goLive = async (route: BoardRoute, slug: string, link: string) => {
    const entry = bySlug(loadList(secretKV()), slug);
    if (!entry) return;
    setNeedFirstBoard(false);
    setLiveReady(false);
    setLiveBoard({ slug, topic: entry.topic });
    const res = await connect(link);
    if (!isCurrentRoute(route)) return;
    // The live link, not res.hostTicket: a relay address may have arrived since.
    const hostLink = res?.hostTicket ? (liveLink() ?? res.hostTicket) : null;
    void updateBoards((l) => {
      let next = setLast(l, slug);
      if (hostLink && (hostLink !== entry.link || !entry.hosted)) {
        next = updateEntry(next, slug, { link: hostLink, hosted: true });
      }
      return next;
    });
    setLiveReady(true);
    setMesh(meshStatus());
    void refreshQuarantine();
    await measured("open:reload", refresh);
  };

  /** `?b=<slug>` (or the All view, unless this is a fingerprint card link), replacing this
   *  entry (a `card` param stays; a link in the hash is dropped). */
  const replaceRoute = (route: BoardRoute, slug: string, fingerprintLink = false) => {
    const next: View = !fingerprintLink && parseView(location.search)?.kind === "all" ? { kind: "all" } : { kind: "board", project: slug };
    const search = viewSearch(location.search, next);
    replaceRouteUrl(route, location.pathname + (hasIncomingInvite() ? filterSearch(search, viewFilter()) : search));
    setView(next);
  };

  /** Switch the live board to listed board `slug` (a new history entry), or just show it when it
   *  is live already. The URL changes now, on the click (a later push is one Back skips); the
   *  connect is queued and reads the URL when it runs, so a Back pressed meanwhile wins. */
  const switchBoard = (slug: string): Promise<void> => {
    const entry = bySlug(loadList(secretKV()), slug);
    if (!entry) return Promise.resolve();
    setBoardLinkNotice(null);
    const next: View = { kind: "board", project: slug };
    if (liveBoard()?.slug === slug && liveLink() === entry.link) {
      if (view().kind !== "board") navigate(next);
      return Promise.resolve();
    }
    flushFilterUrl();
    history.pushState(null, "", location.pathname + filterSearch(archiveSearch(cardSearch(viewSearch(location.search, next), null), false), NO_FILTER));
    filterFromUrl();
    setView(next);
    setArchiveOpen(false);
    setOpen(null);
    return queueRoute();
  };

  // ── Add board (a link from someone else) ──
  const [addBoardReq, setAddBoardReq] = createSignal<AddBoardRequest | null>(null);
  const [savingBoardRequest, setSavingBoardRequest] = createSignal<AddBoardRequest | null>(null);
  const dismissAddBoard = (req: AddBoardRequest, slug: string | null = null): boolean => {
    if (addBoardReq() !== req) return false;
    setAddBoardReq(null);
    req.resolve?.(slug);
    return true;
  };
  const cancelAddBoard = (req: AddBoardRequest) => savingBoardRequest() !== req && dismissAddBoard(req);
  /** The Add-board dialog, prefilled; resolves to the slug added, or null when dismissed without opening it. */
  const askAddBoard = (route: BoardRoute, link: string, slug: string, error?: string) =>
    new Promise<string | null>((resolve) => {
      setBoard("loaded", true); // the dialog shows over the (empty) page, not the loading screen
      setAddBoardReq({ link, slug, error, resolve, isCurrent: () => isCurrentRoute(route) });
    });
  /** Put the board `link` names on the list as `slug`. Returns the error to show, or null. A board
   *  already on the list returns `{ known }`. */
  const addBoardFromLink = async (link: string, slug: string, isCurrent?: () => boolean): Promise<AddBoardResult> => {
    const ticket = link.slice(link.lastIndexOf("#") + 1).trim();
    const topic = ticket ? await linkTopic(ticket) : null;
    if (isCurrent?.() === false) return { error: "The board invite is no longer current." };
    if (topic === null) return { error: "that isn't a board link" };
    const known = byTopic(loadList(secretKV()), topic);
    if (known) return { error: `this board is already here as “${known.slug}”`, known: known.slug };
    try {
      await updateBoards((l) => addEntry(l, { slug, topic, link: ticket, hosted: false, name: null }));
      if (isCurrent?.() === false) return { error: "The board invite is no longer current." };
    } catch (e) {
      return { error: e instanceof Error ? e.message : String(e) };
    }
    return null;
  };
  /** The label a link proposes on this list (its `?b=`, else `board-<topic>`), made free. */
  const proposedLabel = async (link: string): Promise<string> => {
    const ticket = link.slice(link.lastIndexOf("#") + 1).trim();
    const topic = ticket ? await linkTopic(ticket) : null;
    if (topic === null) return "";
    let search = "";
    try { search = new URL(link).search; } catch { /* a bare ticket */ }
    return freeSlug(loadList(secretKV()), proposedSlug(search, topic));
  };

  // ── New board (this browser hosts it) ──
  const [showNewBoard, setShowNewBoard] = createSignal(false);
  /** Start a fresh board named `raw` and make it live. Returns the error to show, or null. */
  const createNewBoard = (raw: string): Promise<string | null> => inBoardOrder(async () => {
    let name: string;
    try { name = cleanBoardName(raw); } catch (e) { return e instanceof Error ? e.message : String(e); }
    const slug = freeSlug(loadList(secretKV()), slugifyBoardName(name) || "board");
    await flushPendingEdits();
    try { startNewBoard(); } catch (e) { return e instanceof Error ? e.message : String(e); }
    setLiveBoard(null);
    const ticket = (await connect(""))?.hostTicket ?? ""; // this browser hosts a fresh board
    const topic = ticket ? await linkTopic(ticket) : null;
    if (topic === null) return "couldn't start a board here (offline?) — reload and try again";
    const link = liveLink() || ticket; // a relay address may have arrived since the connect
    // Once the URL names this board, a reload must be able to find it in the sealed list.
    try {
      await updateBoards((l) => setLast(addEntry(l, { slug, topic, link, hosted: true, name }), slug));
    } catch {
      return "couldn't save the new board on this device";
    }
    // Publish the new route before exposing the live board: initBoard's watched writes
    // can paint its columns before initBoard returns.
    const next: View = { kind: "board", project: slug };
    history.replaceState(null, "", location.pathname + filterSearch(archiveSearch(cardSearch(viewSearch(location.search, next), null), false), NO_FILTER));
    filterFromUrl();
    setView(next);
    setArchiveOpen(false);
    setOpen(null);
    pendingCard = null;
    setLiveBoard({ slug, topic });
    // A relay address may have arrived while the list was being persisted.
    const latestLink = liveLink();
    if (latestLink && latestLink !== link) void updateBoards((l) => updateEntry(l, slug, { link: latestLink }));
    setNeedFirstBoard(false);
    setBoardLinkNotice(null);
    try { await measured("open:initBoard", () => initBoard(slug, name)); } catch (e) { console.warn("couldn't write the new board's name:", e); }
    setLiveReady(true);
    setMesh(meshStatus());
    void refreshQuarantine();
    await measured("open:reload", refresh);
    return null;
  });

  /** Reject a card link without opening a board or leaving its card in the URL. */
  const rejectCardLink = (route: BoardRoute, notice: BoardLinkNotice): "blocked" => {
    setBoardLinkNotice(notice);
    const q = new URLSearchParams(filterSearch(withoutFingerprint(cardSearch(location.search, null)), NO_FILTER));
    q.delete("b");
    q.delete("view");
    const current = liveBoard();
    if (current) {
      if (view().kind === "all") q.set("view", "all");
      else q.set("b", current.slug);
    }
    const search = q.toString();
    replaceRouteUrl(route, location.pathname + (search ? `?${search}` : "") + keptHash());
    filterFromUrl();
    if (!current) {
      setView({ kind: "board", project: "" });
      setNeedFirstBoard(!wsMode && boardList().boards.length === 0);
      setBoard("loaded", true);
    }
    return "blocked";
  };

  /** The board the URL names, with the link to connect over — or "host" (a pre-upgrade browser's
   *  own board: connect with no link), or null (no board yet). A link in the hash is stored (a
   *  link this list doesn't know is added, asking for a label when its slug is taken) and then
   *  dropped from the URL, which keeps only `?b=<slug>`. A `?b=` (and `fp=`, which wins) this
   *  list lacks shows a message, and the last board opens instead (without the URL's card).
   *  An ambiguous or malformed fingerprint blocks the card link without opening a board. */
  const resolveStart = async (route: BoardRoute, fp: string | null): Promise<{ slug: string; link: string } | "host" | "blocked" | null> => {
    const kv = secretKV();
    const list = loadList(kv);
    setBoardList(list);
    const hash = location.hash.slice(1);
    if (hash && fp === null) {
      const topic = await linkTopic(hash);
      if (!isCurrentRoute(route)) return "blocked";
      if (topic === null) {
        console.warn("the URL's #… isn't a board link; ignoring it");
        replaceRouteUrl(route, location.pathname + location.search);
      } else {
        const known = byTopic(list, topic);
        if (known) {
          // A joined board's newer link replaces the stored one. Keep the invite in the URL
          // until the write commits: a reload must find it here or in the sealed list.
          // A board this device hosts keeps its own link.
          if (!known.hosted && known.link !== hash) {
            try {
              await updateBoards((l) => updateEntry(l, known.slug, { link: hash }));
            } catch {
              if (isCurrentRoute(route)) {
                setStartError("Couldn't save the updated board link on this device — reload to try again.");
                setBoard("loaded", true);
              }
              return "blocked";
            }
            if (!isCurrentRoute(route)) return "blocked";
          }
          replaceRoute(route, known.slug);
          return { slug: known.slug, link: hash };
        }
        let slug: string | null = proposedSlug(location.search, topic);
        if (bySlug(list, slug)) {
          slug = await askAddBoard(route, hash, freeSlug(list, slug));
          if (!isCurrentRoute(route)) return "blocked";
        } else {
          const err = await addBoardFromLink(hash, slug, () => isCurrentRoute(route));
          if (!isCurrentRoute(route)) return "blocked";
          if (err) {
            slug = await askAddBoard(route, hash, freeSlug(loadList(kv), slug), err.error);
            if (!isCurrentRoute(route)) return "blocked";
          }
        }
        if (slug !== null) {
          replaceRoute(route, slug);
          return { slug, link: hash };
        }
        replaceRouteUrl(route, location.pathname + filterSearch(location.search, viewFilter())); // cancelled: no link
      }
    }
    const v = parseView(location.search);
    const fresh = loadList(kv);
    // A fingerprint selects the board even when the sender's slug isn't valid here (e.g. MyBoard).
    // Resolve before rewriting b= to the local slug and parsing the card ID (tk_3d6aad83).
    const slug = v?.kind === "board" ? v.project : null;
    const fromUrl = fp !== null || slug !== null ? linkedBoard(fresh, slug, fp) : null;
    if (fromUrl?.kind === "ambiguous") {
      const candidates = sortedEntries({ ...fresh, boards: fromUrl.candidates })
        .map((b) => ({ slug: b.slug, label: b.name ? `${b.name} (${b.slug})` : b.slug }));
      return rejectCardLink(route, { kind: "ambiguous", candidates });
    }
    const named = fromUrl?.kind === "matched" ? fromUrl.entry : null;
    if (fromUrl?.kind === "missing") {
      const notice = { kind: "missing", slug, clash: fromUrl.clash } as const;
      if (slug === null) return rejectCardLink(route, notice);
      setBoardLinkNotice(notice);
      // The last board opens instead, without the URL's card, fingerprint or view filter: they were the missing board's.
      const q = new URLSearchParams(location.search);
      if (q.has("card") || q.has(BOARD_FP_PARAM) || isFilterActive(parseFilterParams(location.search))) {
        replaceRouteUrl(route, location.pathname + filterSearch(withoutFingerprint(cardSearch(location.search, null)), NO_FILTER));
        filterFromUrl();
      }
    }
    const target = named ?? (fresh.last !== null ? bySlug(fresh, fresh.last) : null);
    if (target) {
      replaceRoute(route, target.slug, fp !== null);
      return { slug: target.slug, link: target.link };
    }
    if (hostsOwnBoard()) return "host";
    return null;
  };

  /** A pre-upgrade browser's own hosted board: connect as before (an empty link hosts it), then
   *  put it on the list. */
  const openOwnBoard = async (route: BoardRoute) => {
    const ticket = (await connect(""))?.hostTicket ?? "";
    if (!isCurrentRoute(route)) return;
    const topic = ticket ? await linkTopic(ticket) : null;
    if (!isCurrentRoute(route)) return;
    if (topic === null) {
      setStartError("This browser's board couldn't be opened (offline?) — reload to try again.");
      setBoard("loaded", true);
      return;
    }
    const kv = secretKV();
    const known = byTopic(loadList(kv), topic);
    const slug = known?.slug ?? freeSlug(loadList(kv), "my-board");
    const link = liveLink() || ticket; // a relay address may have arrived since the connect
    if (!known) {
      try {
        await updateBoards((l) => addEntry(l, { slug, topic, link, hosted: true, name: null }));
      } catch {
        if (isCurrentRoute(route)) {
          setStartError("Couldn't save this browser's board on this device — reload to try again.");
          setBoard("loaded", true);
        }
        return;
      }
      if (!isCurrentRoute(route)) return;
    }
    replaceRoute(route, slug);
    awaitUrlCard(route, slug);
    await goLive(route, slug, link);
  };

  /** Open the URL's card once live board `slug` lists it. A `card` naming another board, or
   *  malformed, is dropped from the URL; one the board doesn't list (yet) just never opens. */
  const awaitUrlCard = (route: BoardRoute, slug: string) => {
    const c = parseCardParam(location.search);
    pendingCard = c !== null && c.project === slug ? { card: c, route } : null;
    if (pendingCard === null && new URLSearchParams(location.search).has("card")) {
      replaceRouteUrl(route, location.pathname + cardSearch(location.search, null) + keptHash());
    }
  };

  /** Open the board the URL names (startup, back/forward, a pasted link), and its card. */
  const applyRoute = async (route: BoardRoute) => {
    setStartError("");
    setArchiveOpen(parseArchiveParam(location.search));
    setOpen(null);
    pendingCard = null;
    setBoardLinkNotice(null);
    const fp = linkFingerprint(location.search);
    // A bridge room has no local board fingerprint to match. Only fingerprint-free links work there.
    if (fp.kind === "invalid" || (wsMode && fp.kind !== "absent")) {
      rejectCardLink(route, { kind: "invalid" });
      return;
    }
    if (wsMode) {
      setView({ kind: "board", project: WS_BOARD });
      setLiveBoard({ slug: WS_BOARD, topic: boardId() });
      awaitUrlCard(route, WS_BOARD);
      await connect(location.hash.slice(1));
      if (!isCurrentRoute(route)) return;
      setLiveReady(true);
      setMesh(meshStatus());
      void refreshQuarantine();
      await refresh();
      return;
    }
    const start = await measured("open:route", () => resolveStart(route, fp.kind === "valid" ? fp.value : null));
    if (!isCurrentRoute(route) || start === "blocked") return;
    if (start === "host") return openOwnBoard(route);
    if (start === null) {
      if (liveBoard() === null) {
        setNeedFirstBoard(true);
        setBoard("loaded", true);
      }
      return;
    }
    awaitUrlCard(route, start.slug);
    await goLive(route, start.slug, start.link);
  };
  const queueRoute = () => {
    const key = boardRouteKey(location.href);
    // Back can emit both popstate and hashchange for the same route.
    if (currentRoute?.pending && currentRoute.key === key) return boardChain.then(() => {});
    const route: BoardRoute = { key, pending: true };
    currentRoute = route;
    // Free the old route's dialog wait. If it started a save, that write still runs.
    const req = addBoardReq();
    if (req?.isCurrent?.() === false) dismissAddBoard(req);
    return inBoardOrder(async () => {
      try {
        if (isCurrentRoute(route)) await applyRoute(route);
      } finally {
        route.pending = false;
      }
    });
  };
  const onRoute = (event?: Event) => {
    // A delayed hashchange may arrive after popstate already normalized the address bar.
    if (event instanceof HashChangeEvent && (!event.newURL || boardRouteKey(event.newURL) !== boardRouteKey(location.href))) return;
    filterFromUrl(); // Back/Forward or a pasted link: the filter that entry's URL holds
    void queueRoute().catch(() => {});
  };

  onMount(() => {
    (globalThis as any).riftpipe.boardRefreshes = () => reload.passes();
    // The live board's link, which the address bar no longer shows (console / e2e use).
    (globalThis as any).riftpipe.boardLink = () => liveLink();
    // The live board's fingerprint: the `fp=` its card links carry (console / e2e use).
    (globalThis as any).riftpipe.boardFingerprint = () => {
      const lv = liveBoard();
      return lv === null || wsMode ? null : boardFingerprint(lv.topic);
    };
    // The Share dialog's invite to the live board (`?b=<slug>#<link>`).
    (globalThis as any).riftpipe.shareLink = () => shareLink();

    // One subscription for every change to the synced tree — our own edits, a
    // peer's merged edit, or another tab in this profile. All funnel through the
    // file API's `watch`; each rereads the changed card (`reload.changed`). The event log lives
    // under events/ and doesn't affect the board view, so skip those. No SSE, no server.
    // Live sketch strokes rewrite a canvas log up to 20×/s; the Sketch watches those itself.
    watch((path) => {
      if (isEventLogPath(path) || isCanvasPath(path)) return;
      void reload.changed(path);
    });

    // Live connection status for the header pill.
    onMeshStatus(setMesh);
    onMeshCatchUpHold((topic, held) => setRecoveryHeldTopic((current) => held ? topic : current === topic ? undefined : current));
    onMeshCaughtUp((topic) => {
      const lv = liveBoard();
      if (liveReady() && lv?.topic === topic && !columnsSynced()) void refresh();
    });

    void (async () => {
      const siteConfig = loadSiteConfig();
      await measured("open:ready", ready);
      setNewBoards((await siteConfig).newBoards);
      migrateList(localStorage, secretKV());
      setBoardList(loadList(secretKV()));
      setMyId(auth.deviceId());
      refreshAuth();
      // Poll the lib's auth state — it changes as the board is locked or as
      // grants/genesis arrive from peers over the mesh.
      setInterval(refreshAuth, 2000);
      onRoute();
    })();

    // Pasting a share link into this tab changes the hash; back/forward changes the route.
    window.addEventListener("hashchange", onRoute);
    window.addEventListener("popstate", onRoute);
    // Another tab changed this browser's board list (added a board, saw a new name).
    window.addEventListener("storage", (e) => {
      if (e.key === BOARD_LIST_KEY) setBoardList(loadList(secretKV()));
      // Another tab opened a card of the live board: its dot goes here too.
      const lv = liveBoard();
      if (lv !== null && e.key === seenKey(lv.topic)) setSeen(loadSeen(localStorage, lv.topic, new Date().toISOString()));
    });

    // A hosted board's link with its relay address, once the endpoint reached a relay.
    window.addEventListener("riftpipe:host-ticket", (e) => {
      const ticket = (e as CustomEvent<string>).detail;
      if (typeof ticket === "string" && ticket) void adoptHostTicket(ticket);
    });

    // The library fires this when a peer speaks a different protocol version.
    window.addEventListener("riftpipe:protocol-mismatch", (e) => {
      try {
        const d = JSON.parse((e as CustomEvent<string>).detail);
        setVersionMismatch({ theirs: d.theirs, ours: d.ours });
      } catch (_e) {
        setVersionMismatch({ theirs: -1, ours: -1 });
      }
    });

    // Escape closes a dialog, else the Activity panel (not while a card drawer is on top).
    window.addEventListener("keydown", (e) => {
      if (e.key !== "Escape") return;
      if (showHelp()) return void setShowHelp(false);
      if (showShare()) return void setShowShare(false);
      if (showNewBoard()) return void setShowNewBoard(false);
      const req = addBoardReq();
      if (req) {
        cancelAddBoard(req);
        return;
      }
      if (showActivity() && !open()) closeActivity();
    });

    // `/` focuses the board search — not while typing in a field, or with a dialog or a card open.
    window.addEventListener("keydown", (e) => {
      if (e.key !== "/" || e.ctrlKey || e.metaKey || e.altKey || e.defaultPrevented) return;
      const t = e.target;
      if (t instanceof HTMLElement && (t.isContentEditable || t.closest("input, textarea, select"))) return;
      if (open() || showShare() || showNewBoard() || addBoardReq() || showHelp() || !boardSearchInput?.isConnected) return;
      e.preventDefault();
      boardSearchInput.focus();
      boardSearchInput.select();
    });

    // The board's shortcuts (`shortcuts.ts`; `?` lists them): never while typing in a field, nor with a card or a
    // dialog open (the help itself still toggles with `?`).
    window.addEventListener("keydown", (e) => {
      if (e.defaultPrevented || isTypingTarget(e.target)) return;
      const action = shortcutFor(e);
      if (action === null || open() || showShare() || showNewBoard() || addBoardReq()) return;
      if (action === "help") {
        e.preventDefault();
        setShowHelp((v) => !v);
        return;
      }
      if (showHelp() || liveBoard() === null || noAccess() || archiveShown()) return;
      // Arrows only from a card, or with nothing focused: elsewhere (the Activity panel, a list) they scroll.
      const t = e.target;
      if (isDir(action) && t !== document.body && !(t instanceof Element && t.closest("article.card"))) return;
      // A held [ or ] would queue the same move again before the board repaints.
      if (e.repeat && (action === "move-left" || action === "move-right")) return;
      if (runShortcut(action)) e.preventDefault();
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
  // When each card last changed (its newest event, on any peer): the tiles' staleness.
  const lastChange = createMemo(() => lastChangeByCard(historyEvents()));
  const staleOf = (card: ProjCard) => {
    if (card.done || card.readonly) return null;
    const ts = lastChange().get(card.id);
    const s = staleness(ts, historyNow());
    return s && ts ? { ...s, ts } : null;
  };
  // ── What this device has seen (`seen.ts`): per board, in localStorage; never synced ──
  const [seen, setSeen] = createSignal<SeenState | null>(null);
  createEffect(() => {
    const lv = liveBoard();
    setSeen(lv === null ? null : loadSeen(localStorage, lv.topic, new Date().toISOString()));
  });
  /** When each card last changed on another device: the changed dot's clock. */
  const othersChange = createMemo(() => lastChangeByOthers(historyEvents(), myId()));
  /** Whether `card` (the live board's) changed on another device since this device last opened it. */
  const changedSince = (card: ProjCard): boolean => {
    const s = seen();
    return s !== null && !card.readonly && isChanged(s, card.id, othersChange().get(card.id));
  };
  /** Mark live-board card `id` seen now (`markSeen`), dropping entries of cards no longer on the board.
   *  Built on what is stored, not this tab's copy: another tab's mark whose `storage` event hasn't
   *  arrived yet stays. */
  const markCardSeen = (id: string) => untrack(() => {
    const lv = liveBoard();
    const mine = seen();
    if (lv === null || mine === null) return;
    const s = readSeen(localStorage, lv.topic) ?? mine;
    const keep = new Set(board.cards.filter((c) => c.project === lv.slug).map((c) => c.id));
    const next = markSeen(s, id, new Date().toISOString(), othersChange().get(id), keep);
    saveSeen(localStorage, lv.topic, next);
    setSeen(next);
  });
  // Opening a card marks it seen, and so does closing it (what changed while it was open was seen too).
  let seenOpen: CardRef | null = null;
  createEffect(() => {
    const c = openCard();
    const lv = untrack(liveBoard);
    for (const r of [seenOpen, c]) if (r !== null && lv !== null && r.project === lv.slug) markCardSeen(r.id);
    seenOpen = c;
  });
  // The tab title: the board and how many of its cards wait in Review, e.g. "(3) riftpipe"; index.html's
  // title while the board has none.
  createEffect(() => {
    if (!board.loaded) return;
    document.title = tabTitle(board.title, noAccess() ? 0 : reviewCount(board.cards));
  });
  const titleOf = (id: string) => board.cards.find((c) => c.id === id)?.title ?? pastTitles().get(id) ?? id;
  const viewer = (): Viewer => ({ me: myId(), owner: authState().author });

  const cardsIn = (col: string): ProjCard[] => {
    const f = viewFilter();
    return board.cards
      .filter((c) =>
        c.column === col && !(view().kind === "all" && f.hiddenBoards.includes(c.project)) &&
        matchesTags(c.tags, f) && matchesBoardSearch(c, f.query)
      )
      .sort((a, b) => a.position - b.position || a.project.localeCompare(b.project));
  };
  /** The columns the view filter leaves on the board, in board order. */
  const visibleColumns = createMemo(() => board.columns.filter((c) => !viewFilter().hiddenColumns.includes(c)));
  /** The cards the filters leave on the board, every shown column: what the board search's status counts. */
  const shownCount = createMemo(() => visibleColumns().reduce((n, col) => n + cardsIn(col).length, 0));
  /** Whether the view filter wants or excludes any tag. */
  const tagFiltered = () => viewFilter().tags.length > 0 || viewFilter().noTags.length > 0;
  /** The tags the Tag select offers: every tag on the shown cards that isn't in the filter yet. */
  const tagChoices = createMemo(() =>
    allTags(board.cards).filter((t) => !viewFilter().tags.includes(t) && !viewFilter().noTags.includes(t))
  );
  /** Its "Cards without" choices: `ungroomed` first and always (groomed only), then the rest. */
  const withoutChoices = createMemo(() =>
    [UNGROOMED, ...tagChoices().filter((t) => t !== UNGROOMED)]
      .filter((t) => !viewFilter().tags.includes(t) && !viewFilter().noTags.includes(t))
  );
  /** The archive page is shown in place of the columns (it has its own search). */
  const archiveShown = () => archiveOpen() && view().kind === "board" && liveBoard() !== null && !noAccess();
  /** The board search is there whenever the columns show cards. */
  const boardSearchShown = () => liveBoard() !== null && !noAccess() && !archiveShown();

  // Drop a card into a column: move it (and append to the bottom of that column).
  const moveToColumn = async (key: string, col: string) => {
    if (readOnly() || !columnsSynced()) return;
    const card = board.cards.find((c) => c.key === key);
    if (!card || card.readonly || (card.column === col && card.lostColumn === undefined)) return;
    if (!(board.colsOf[card.project] ?? []).includes(col)) {
      alert(`“${projectTitle(card.project)}” has no “${col}” column — the card stays in “${card.column}”.`);
      return;
    }
    const end = board.cards
      .filter((c) => c.project === card.project && c.column === col)
      .reduce((m, c) => Math.max(m, c.position), 0) + 1;
    await patchCard(card.project, card.id, { column: col, position: end });
  };
  /** Focus card `key`'s title (in `column`, when given), retrying while a reload paints it (up to ~3 s). */
  const focusCard = (key: string, column?: string, tries = 60) => {
    const inCol = column === undefined ? "" : `section.column[data-column="${CSS.escape(column)}"] `;
    // The user went on to type somewhere while the card repainted: leave the focus there.
    if (isTypingTarget(document.activeElement)) return;
    const el = document.querySelector<HTMLElement>(`${inCol}article.card[data-card-key="${CSS.escape(key)}"] .title-link`);
    if (el) {
      el.focus();
      el.scrollIntoView({ block: "nearest", inline: "nearest" });
    } else if (tries > 0) setTimeout(() => focusCard(key, column, tries - 1), 50);
  };
  /** Run board shortcut `action` (`shortcuts.ts`); whether it did anything (then the key's default is prevented). */
  const runShortcut = (action: Exclude<ShortcutAction, "help">): boolean => {
    if (action === "new") {
      const col = readOnly() ? null : newCardColumn(board.columns, visibleColumns());
      const input = col === null ? null : document.querySelector<HTMLInputElement>(`section.column[data-column="${CSS.escape(col)}"] .add-card input[type=text]`);
      input?.focus();
      return input != null;
    }
    const current = (document.activeElement as HTMLElement | null)?.closest<HTMLElement>("article.card[data-card-key]")?.dataset.cardKey ?? null;
    if (action === "move-left" || action === "move-right") {
      const card = current === null ? undefined : board.cards.find((c) => c.key === current);
      if (!card || card.readonly || readOnly()) return false;
      const cols = (board.colsOf[card.project] ?? board.columns).filter((c) => !viewFilter().hiddenColumns.includes(c));
      const to = neighbourColumn(cols, card.column, action === "move-left" ? -1 : 1);
      if (to === null) return false;
      void moveToColumn(card.key, to).then(() => focusCard(card.key, to));
      return true;
    }
    const grid = [...document.querySelectorAll<HTMLElement>("main.columns section.column")]
      .map((s) => [...s.querySelectorAll<HTMLElement>("article.card[data-card-key]")].map((a) => a.dataset.cardKey ?? ""));
    const next = stepFocus(grid, current === null ? null : findPos(grid, current), action);
    if (next === null) return false;
    focusCard(grid[next.col][next.row]);
    return true;
  };
  const [archiving, setArchiving] = createSignal(false);
  /** "Archive done cards": every card in the Done column `col` of the live board, after a confirm. */
  const archiveDoneCards = async (col: string) => {
    const lv = liveBoard();
    if (lv === null || readOnly() || archiving()) return;
    const n = board.cards.filter((c) => c.column === col && c.project === lv.slug).length;
    if (n === 0) return;
    if (!confirm(`Archive the ${n === 1 ? "card" : `${n} cards`} in ${col}? ${n === 1 ? "It moves" : "They move"} to the board's archive on every device; Reopen there brings one back.`)) return;
    const o = open();
    if (o !== null && board.cards.some((c) => c.project === o.project && c.id === o.id && c.column === col)) showCard(null, true);
    setArchiving(true);
    try {
      await archiveDone(lv.slug);
    } catch (e) {
      alert(e instanceof Error ? e.message : String(e));
    } finally {
      setArchiving(false);
    }
    void refresh();
  };

  // ── Column edits (`columnEdit.ts`, written to board.md like the CLI writes it) ──
  /** Columns can be edited: the board view of a live board this device may write, not the archive page. */
  const canEditColumns = () => view().kind === "board" && columnsSynced() && board.liveColumns?.hasBoardMd === true
    && !readOnly() && !noAccess() && !archiveShown();
  /** Run column edit `op` on the live board; its error (a taken name, a column that still holds cards) is shown. */
  const editColumns = async (op: (slug: string) => Promise<unknown>) => {
    const lv = liveBoard();
    if (lv === null || !canEditColumns()) return;
    try {
      await op(lv.slug);
    } catch (e) {
      alert(e instanceof Error ? e.message : String(e));
    }
    void refresh();
  };
  /** "+ Add column": ask for a name; the column goes before Done. */
  const addColumnPrompt = () => {
    const name = prompt("New column name:");
    if (name === null || !name.trim()) return;
    void editColumns((slug) => addColumn(slug, name));
  };
  /** The column menu's "Rename…": ask for the new name; the column's cards follow. */
  const renameColumnPrompt = (col: string) => {
    const name = prompt(`Rename the column “${col}”:`, col);
    if (name === null || !name.trim() || name.trim() === col) return;
    void editColumns((slug) => renameColumn(slug, col, name));
  };
  /** Move column `col` to index `to` of the live board's columns. */
  const moveColumnTo = (col: string, to: number) => void editColumns((slug) => moveColumn(slug, col, to));
  /** The shown column next to `col` (`dir` -1 left, 1 right), or null at that end: Move left/right skip hidden ones. */
  const shownNeighbour = (col: string, dir: -1 | 1) => neighbourColumn(visibleColumns(), col, dir);
  /** The menu's Move left/right: `col` takes the place of its shown neighbour that way (past any hidden column). */
  const moveColumnPast = (col: string, dir: -1 | 1) => {
    const to = shownNeighbour(col, dir);
    if (to !== null) moveColumnTo(col, board.columns.indexOf(to));
  };
  /** Whether live-board column `col` holds no card (then its Remove is offered). */
  const columnEmpty = (col: string) => {
    const lv = liveBoard();
    return lv !== null && !board.cards.some((c) => c.project === lv.slug && c.column === col);
  };

  /** Another board's card (All view): open that board, then the card. */
  const openOtherCard = async (card: ProjCard) => {
    await switchBoard(card.project);
    // The switch was this click's history entry: the card joins it, so one Back returns to All.
    if (liveBoard()?.slug === card.project) showCard({ project: card.project, id: card.id }, true);
  };

  const renameCurrent = async () => {
    const lv = liveBoard();
    if (readOnly() || view().kind !== "board" || lv === null) return;
    const name = prompt("Rename this board:", board.title);
    if (!name || !name.trim()) return;
    try {
      const clean = await renameBoard(lv.slug, name);
      if (!wsMode) void updateBoards((l) => updateEntry(l, lv.slug, { name: clean }));
    } catch (e) {
      alert(e instanceof Error ? e.message : String(e));
    }
    void refresh();
  };

  /** The invite to the live board: its slug (a joiner's proposed label) and its link — the
   *  board's secret, put in a URL on purpose (the address bar never shows it). */
  const shareLink = () =>
    wsMode ? location.href : boardInviteLink(location.href, liveBoard()?.slug ?? "", liveLink() ?? "");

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
        <Show when={!wsMode && projects().length > 0}>
          <select
            class="board-select"
            title="Board"
            onChange={(e) => {
              const val = e.currentTarget.value;
              if (val === "all") navigate({ kind: "all" });
              else void switchBoard(val.slice(2));
            }}
          >
            <Show when={liveBoard() === null}><option value="" selected disabled>Choose a board</option></Show>
            <For each={projects()}>
              {(pr) => <option value={`b:${pr.slug}`} selected={view().kind === "board" && project() === pr.slug}>{boardPickerLabel(pr)}</option>}
            </For>
            <Show when={liveBoard() !== null}>
              <option value="all" selected={view().kind === "all"}>All boards</option>
            </Show>
          </select>
        </Show>
        <Show when={mesh().state !== "idle"}>
          <span class={`mesh-status ${mesh().state}`} title="peer-to-peer connection">
            {meshLabel(mesh())}
          </span>
        </Show>
        <div class="topbar-actions">
          <Show when={view().kind === "board" && liveBoard() !== null && !readOnly()}>
            <button class="rename-board" title="Rename this board (every device sees the new name)" onClick={() => void renameCurrent()}>Rename</button>
          </Show>
          <Show when={liveBoard() !== null}>
            <button class="share-btn" title="Share this board and set who can open it" onClick={() => setShowShare(true)}>
              Share
            </button>
            <button
              ref={activityToggle}
              classList={{ "activity-toggle": true, active: showActivity() }}
              title={view().kind === "all" ? `History of “${liveName()}” (the open board)` : "Board history"}
              aria-expanded={showActivity()}
              aria-controls="activity-panel"
              onClick={() => setShowActivity((v) => !v)}
            >
              Activity
            </button>
          </Show>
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
          <Show when={!wsMode}>
            <Show when={newBoards()}>
              <button class="new-board" title="Start a fresh, empty board with its own share link" onClick={() => setShowNewBoard(true)}>
                New board
              </button>
            </Show>
            <button class="add-board" title="Add a board someone shared with you (paste its link)" onClick={() => setAddBoardReq({ link: "", slug: "" })}>
              Add board
            </button>
          </Show>
          <button class="shortcuts-btn" aria-label="Keyboard shortcuts" aria-keyshortcuts="?" title="Keyboard shortcuts (?)" onClick={() => setShowHelp(true)}>?</button>
          <select class="theme-select" aria-label="Theme" title="Theme (this device only)"
            onChange={(e) => setTheme(parseThemeChoice(e.currentTarget.value))}>
            <option value="system" selected={theme() === "system"}>Theme: System</option>
            <For each={THEMES}>{(t) => <option value={t.id} selected={theme() === t.id}>{t.label}</option>}</For>
          </select>
        </div>
      </header>
      <Show when={showShare()}>
        <>
          <div class="share-backdrop" onClick={() => setShowShare(false)} />
          <div class="share-dialog" role="dialog" aria-label="Share">
            <h3>Share “{board.title}”</h3>
            <div class="share-link">
              <input class="share-link-input" readOnly value={shareLink()} onFocus={(e) => e.currentTarget.select()} />
              <button class="copy-link-btn" onClick={() => void navigator.clipboard?.writeText(shareLink())}>Copy link</button>
            </div>
            <label class="share-access">
              General access
              <select
                class="access-select"
                disabled={!(authState().locked && authState().isAdmin)}
                onChange={async (e) => {
                  const select = e.currentTarget;
                  if (!(await setAccess(select.value as AccessMode))) select.value = authState().access;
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
      <Show when={showHelp()}>
        <ShortcutsHelp onClose={() => setShowHelp(false)} />
      </Show>
      <Show when={showNewBoard()}>
        <>
          <div class="new-board-backdrop" onClick={() => setShowNewBoard(false)} />
          <div class="new-board-dialog" role="dialog" aria-label="New board">
            <h3>New board</h3>
            <p class="auth-hint">A fresh, empty board this browser hosts, with its own share link. Your other boards stay on the list.</p>
            <NewBoardForm submit={createNewBoard} onDone={() => setShowNewBoard(false)} />
            <button type="button" class="new-board-cancel" onClick={() => setShowNewBoard(false)}>Cancel</button>
          </div>
        </>
      </Show>
      <Show when={addBoardReq()} keyed>
        {(req) => {
          const isCurrent = () => addBoardReq() === req && req.isCurrent?.() !== false;
          return (
            <AddBoardDialog
              request={req}
              isCurrent={isCurrent}
              saving={savingBoardRequest() === req}
              add={async (link, slug) => {
                setSavingBoardRequest(req);
                try {
                  return await addBoardFromLink(link, slug, isCurrent);
                } finally {
                  if (savingBoardRequest() === req) setSavingBoardRequest(null);
                }
              }}
              propose={proposedLabel}
              onAdded={(slug) => {
                if (dismissAddBoard(req, slug) && !req.resolve) void switchBoard(slug);
              }}
              onSwitch={(slug) => {
                const current = isCurrent();
                if (cancelAddBoard(req) && current) void switchBoard(slug);
              }}
              onCancel={() => cancelAddBoard(req)}
            />
          );
        }}
      </Show>
      <Show when={liveBoard() !== null}>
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
              <Show when={mesh().state !== "connected" || mesh().peers === 0}>
                <span class="auth-hint">not connected — sync before removing a device: its card edits this device hasn't received yet get undone too</span>
              </Show>
              <For each={members().filter((m) => !m.me)}>
                {(m) => (
                  <span class="member">
                    <span class="req-id" title={`device ${m.device}`}>{m.device.slice(0, 8)}… · {m.role}</span>
                    <Show when={!m.founder}>
                      <button class="revoke-btn" title="Remove this device as a member. After revocation and key rotation, it cannot read new Restricted content. With the link it can still read as a Viewer or read and write as an Editor. Its card-text edits that this browser hasn't received yet may be undone, so sync first." disabled={removing().has(m.device)} onClick={() => revoke(m.device)}>Remove</button>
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
          <Show when={authError()}><span class="auth-hint" role="alert">{authError()}</span></Show>
          <span class="device-id" title="this browser's device id">
            id: {authState().device.slice(0, 10)}…
          </span>
        </div>
      </Show>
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
      <Show when={showQuarantine() && quarantine().length > 0}>
        <div class="quarantine" id="quarantine-panel">
          <p class="quarantine-intro">
            These files are from an older version of this app, kept aside on this device only. They may
            belong to another board — restoring puts them back in the shared tree (it leaves this list)
            and syncs them to everyone here.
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
      <Show when={waitingForColumns()}>
        <p class="board-columns-syncing" role="status">{recoveryHeldTopic() === waitingForColumns()
          ? "Waiting for this board’s text recovery to finish…"
          : columnSyncWarningTopic() === waitingForColumns()
            ? "Connect to the board’s host to add cards"
            : "Waiting for this board’s columns to sync…"}</p>
      </Show>
      <Show when={boardLinkNotice()}>
        {(notice) => (
          <div class="missing-board" role="status">
            <span>{boardLinkNoticeText(notice())}</span>
            <button type="button" class="missing-board-dismiss" aria-label="Dismiss" title="Dismiss" onClick={() => setBoardLinkNotice(null)}>×</button>
          </div>
        )}
      </Show>
      <Show when={needFirstBoard()}>
        <div class="first-board">
          <Show
            when={newBoards()}
            fallback={<>
              <h2>Open a board link</h2>
              <p>This site opens boards shared with you. Paste the link someone sent you.</p>
            </>}
          >
            <h2>Name your first board</h2>
            <p>A board this browser hosts, with its own share link. Boards shared with you open from their link.</p>
            <NewBoardForm submit={createNewBoard} />
          </Show>
          <OpenBoardLink add={addBoardFromLink} propose={proposedLabel} onAdded={(slug) => void switchBoard(slug)} />
        </div>
      </Show>
      <Show when={startError()}><p class="start-error">{startError()}</p></Show>
      <Show when={view().kind === "all" && projects().length > 1}>
        <div class="project-filter">
          <For each={projects()}>
            {(pr) => (
              <label class="project-filter-item">
                <input
                  type="checkbox"
                  checked={!viewFilter().hiddenBoards.includes(pr.slug)}
                  onChange={(e) => updateFilter(withBoardHidden(viewFilter(), pr.slug, !e.currentTarget.checked))}
                />
                <span class="project-tag" style={{ "--project-hue": String(projectHue(pr.slug)) }}>{pr.title}</span>
              </label>
            )}
          </For>
        </div>
      </Show>
      <Show when={boardSearchShown() || (liveBoard() !== null && (allTags(board.cards).length > 0 || tagFiltered()))}>
        <div class="filter-bar">
          <Show when={boardSearchShown()}>
            <div class="board-search-box" role="search">
              <input
                ref={boardSearchInput}
                class="board-search"
                type="search"
                placeholder="Search cards"
                aria-label="Search cards by title, description or tag"
                aria-keyshortcuts="/"
                title="Search cards by title, description or tag (press / to focus, Esc to clear)"
                value={boardQuery()}
                onInput={(e) => updateFilter({ ...viewFilter(), query: e.currentTarget.value }, true)}
                onKeyDown={(e) => {
                  if (e.key !== "Escape") return;
                  if (boardQuery() === "") return void e.currentTarget.blur();
                  e.preventDefault();
                  e.stopPropagation();
                  updateFilter({ ...viewFilter(), query: "" });
                }}
              />
              <kbd class="board-search-key" aria-hidden="true">/</kbd>
            </div>
          </Show>
          <Show when={allTags(board.cards).length > 0 || tagFiltered()}>
            <label>Tag{" "}
              <select
                class="tag-filter"
                aria-label="Add a tag filter"
                value=""
                onChange={(e) => {
                  const choice = tagChoice(e.currentTarget.value);
                  e.currentTarget.value = "";
                  if (choice !== null) updateFilter(withTag(viewFilter(), choice.tag, choice.mode));
                }}
              >
                <option value="">add…</option>
                <optgroup label="Cards with">
                  <For each={tagChoices()}>{(t) => <option value={t}>#{t}</option>}</For>
                </optgroup>
                <optgroup label="Cards without">
                  <For each={withoutChoices()}>
                    {(t) => <option value={`!${t}`}>{t === UNGROOMED ? `groomed only (no #${UNGROOMED})` : `not #${t}`}</option>}
                  </For>
                </optgroup>
              </select>
            </label>
            <For each={viewFilter().tags}>
              {(t) => (
                <button
                  type="button"
                  class="filter-chip"
                  data-filter={`tag:${t}`}
                  aria-label={`Drop the filter: with #${t}`}
                  title={`Showing cards with #${t}: click to drop this filter`}
                  onClick={() => updateFilter(withTag(viewFilter(), t, null))}
                >
                  #{t} <span aria-hidden="true">×</span>
                </button>
              )}
            </For>
            <For each={viewFilter().noTags}>
              {(t) => (
                <button
                  type="button"
                  class="filter-chip without"
                  data-filter={`notag:${t}`}
                  aria-label={`Drop the filter: without #${t}`}
                  title={`Showing cards without #${t}: click to drop this filter`}
                  onClick={() => updateFilter(withTag(viewFilter(), t, null))}
                >
                  not #{t} <span aria-hidden="true">×</span>
                </button>
              )}
            </For>
          </Show>
          <Show when={boardSearchShown() && board.columns.length > 0}>
            <details class="column-filter" onKeyDown={menuKeyDown} onFocusOut={menuFocusOut}>
              <summary>{columnFilterLabel(board.columns, viewFilter())}</summary>
              <div class="column-filter-list" tabIndex={-1}>
                <For each={board.columns}>
                  {(c) => (
                    <label class="column-filter-item">
                      <input
                        type="checkbox"
                        data-column={c}
                        checked={!viewFilter().hiddenColumns.includes(c)}
                        onChange={(e) => updateFilter(withColumnHidden(viewFilter(), c, !e.currentTarget.checked))}
                      />
                      {c}
                    </label>
                  )}
                </For>
              </div>
            </details>
          </Show>
          <span classList={{ "board-search-status": true, nomatch: shownCount() === 0 }} role="status">
            {boardSearchShown() ? boardFilterStatus(shownCount(), boardQuery(), viewFilter()) : ""}
          </span>
          <Show when={boardSearchShown() && shownCount() === 0 && boardQuery().trim() !== ""}>
            <button
              type="button"
              class="board-search-clear"
              onClick={() => { updateFilter({ ...viewFilter(), query: "" }); boardSearchInput?.focus(); }}
            >
              Clear search
            </button>
          </Show>
          <Show when={isFilterActive(viewFilter())}>
            <button type="button" class="clear-filters" onClick={() => updateFilter(NO_FILTER)}>
              Clear filters
            </button>
          </Show>
        </div>
      </Show>
      <Show
        when={archiveShown()}
        fallback={
      <main classList={{ columns: true, "with-activity": showActivity() }}>
        <For each={visibleColumns()}>
          {(col) => (
            <section
              classList={{ column: true, "drag-over": dragOverCol() === col }}
              data-column={col}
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
                const movedCol = draggedCol();
                if (movedCol !== null) {
                  // A column's title dropped here: it takes this column's place.
                  setDraggedCol(null);
                  setDragOverCol(null);
                  if (movedCol !== col) moveColumnTo(movedCol, board.columns.indexOf(col));
                  return;
                }
                if (readOnly() || !columnsSynced()) return;
                const key = e.dataTransfer?.getData("text/plain") || draggedId();
                setDragOverCol(null);
                setDraggedId(null);
                if (key) moveToColumn(key, col);
              }}
            >
              <div class="column-head">
                <h2
                  class="column-title"
                  draggable={canEditColumns()}
                  title={canEditColumns() ? "Drag onto another column to move this one there" : undefined}
                  onDragStart={(e) => {
                    if (!canEditColumns()) return;
                    e.stopPropagation();
                    setDraggedCol(col);
                    e.dataTransfer?.setData(COLUMN_DRAG_TYPE, col);
                    if (e.dataTransfer) e.dataTransfer.effectAllowed = "move";
                  }}
                  onDragEnd={() => {
                    setDraggedCol(null);
                    setDragOverCol(null);
                  }}
                >
                  {col}
                </h2>
                <Show when={canEditColumns()}>
                  <details class="column-menu" onKeyDown={menuKeyDown} onFocusOut={menuFocusOut}>
                    <summary class="column-menu-btn" aria-label={`Column “${col}”: rename, move or remove`} title="Column actions">⋯</summary>
                    <div class="column-menu-list" tabIndex={-1}>
                      <button type="button" class="column-rename" onClick={(e) => { closeDetails(e); renameColumnPrompt(col); }}>
                        Rename…
                      </button>
                      <button
                        type="button"
                        class="column-left"
                        disabled={shownNeighbour(col, -1) === null}
                        onClick={(e) => { closeDetails(e); moveColumnPast(col, -1); }}
                      >
                        Move left
                      </button>
                      <button
                        type="button"
                        class="column-right"
                        disabled={shownNeighbour(col, 1) === null}
                        onClick={(e) => { closeDetails(e); moveColumnPast(col, 1); }}
                      >
                        Move right
                      </button>
                      <button
                        type="button"
                        class="column-remove"
                        disabled={!columnEmpty(col) || board.columns.length <= 1}
                        title={columnEmpty(col) ? undefined : "Only an empty column can be removed: move or archive its cards first"}
                        onClick={(e) => { closeDetails(e); void editColumns((slug) => removeColumn(slug, col)); }}
                      >
                        Remove
                      </button>
                    </div>
                  </details>
                </Show>
              </div>
              <Show when={view().kind === "board" && liveBoard() !== null && !noAccess() && isDoneColumn(board.columns, col)}>
                <div class="archive-bar">
                  <Show when={!readOnly() && board.cards.some((c) => c.column === col)}>
                    <button
                      type="button"
                      class="archive-done"
                      disabled={archiving()}
                      title="Move every card in this column to the board's archive (Reopen there brings one back)"
                      onClick={() => void archiveDoneCards(col)}
                    >
                      Archive done cards
                    </button>
                  </Show>
                  <Show when={board.archived > 0}>
                    <a
                      class="archive-link"
                      href={archiveUrl(true)}
                      onClick={(e) => { e.preventDefault(); showArchive(true); }}
                    >
                      Archive ({board.archived})
                    </a>
                  </Show>
                </div>
              </Show>
              <div class="cards">
                <For each={noAccess() ? [] : cardsIn(col)}>
                  {(card) => (
                    <article
                      classList={{
                        card: true,
                        done: card.done,
                        dragging: draggedId() === card.key,
                        readonly: card.readonly,
                      }}
                      data-card-key={card.key}
                      draggable={!readOnly() && !card.readonly}
                      title={card.readonly ? `On “${projectTitle(card.project)}” — click to open that board` : undefined}
                      onClick={() => { if (card.readonly) void openOtherCard(card); }}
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
                          <span class="project-tag" style={{ "--project-hue": String(projectHue(card.project)) }} title={card.project}>{projectTitle(card.project)}</span>
                        </div>
                      </Show>
                      <Show when={changedSince(card)}>
                        <span class="changed-dot" role="img" aria-label="Changed since you last opened it" title="Changed since you last opened it" />
                      </Show>
                      <span
                        class="title title-link"
                        role="button"
                        tabIndex={0}
                        onClick={() => { if (!card.readonly) showCard({ project: card.project, id: card.id }); }}
                        onKeyDown={(e) => {
                          if ((e.key === "Enter" || e.key === " ") && !card.readonly) {
                            e.preventDefault();
                            showCard({ project: card.project, id: card.id });
                          }
                        }}
                      >
                        {card.title}
                      </span>
                      <Show when={card.lostColumn}>
                        {(lost) => (
                          <div class="lost-column" title="Renamed or removed while this card was in it: move the card to a column">
                            column “{lost()}” no longer exists
                          </div>
                        )}
                      </Show>
                      <Show when={isDoingColumn(card.column) ? card.worker : undefined}>
                        {(w) => {
                          const last = createMemo(() => lastActivity(w(), card.id, historyEvents()));
                          return (
                            <div class="card-worker" title={`${w().who} picked this up ${absoluteTime(w().startedAt)}; last wrote to it ${absoluteTime(last())}`}>
                              <span class="worker-chip"><span class="visually-hidden">On it: </span>{w().who}</span>
                              <span class="worker-age"><span class="visually-hidden">last wrote </span>{relativeTime(notAfter(last(), historyNow()), historyNow())}</span>
                            </div>
                          );
                        }}
                      </Show>
                      <Show when={card.subtasks.total > 0 || staleOf(card)}>
                        <div class="card-meta">
                          <Show when={card.subtasks.total > 0}>
                            <SubtaskProgressBar progress={card.subtasks} />
                          </Show>
                          <Show when={staleOf(card)}>
                            {(s) => (
                              <span
                                classList={{ stale: true, very: s().very }}
                                title={`No change for ${s().days} days (last: ${absoluteTime(s().ts)})`}
                              >
                                <span aria-hidden="true">{s().days}d</span>
                                <span class="visually-hidden">no change for {s().days} days</span>
                              </span>
                            )}
                          </Show>
                        </div>
                      </Show>
                      <Show when={card.tags.length > 0 || card.assignee !== null}>
                        <div class="card-tags">
                          <Show when={card.assignee}>
                            {(a) => <span class="assignee-chip" title={`Assigned to ${a()}`}>@{a()}</span>}
                          </Show>
                          <For each={card.tags}>{(t) => <span classList={{ "tag-chip": true, ungroomed: t === UNGROOMED }}>#{t}</span>}</For>
                        </div>
                      </Show>
                    </article>
                  )}
                </For>
              </div>
              <Show when={!readOnly() && columnsSynced() && (board.colsOf[liveBoard()?.slug ?? ""] ?? []).includes(col)}>
                <AddCard
                  col={col}
                  project={view().kind === "all" ? null : project()}
                  choices={() => projects().filter((pr) => pr.slug === liveBoard()?.slug && (board.colsOf[pr.slug] ?? []).includes(col))}
                />
              </Show>
            </section>
          )}
        </For>
        <Show when={canEditColumns()}>
          <div class="add-column">
            <button type="button" class="add-column-btn" onClick={() => addColumnPrompt()}>
              + Add column
            </button>
          </div>
        </Show>
      </main>
        }
      >
        <ArchivePage
          project={liveBoard()?.slug ?? ""}
          readOnly={readOnly}
          withActivity={showActivity}
          onBack={() => showArchive(false)}
          onChanged={() => void refresh()}
          onOpen={(id) => showCard({ project: liveBoard()?.slug ?? "", id })}
          cardHref={(id) => location.pathname + cardSearch(location.search, { project: liveBoard()?.slug ?? "", id }) + keptHash()}
        />
      </Show>
      <Show when={showActivity()}>
        <ActivityPanel
          viewer={viewer}
          titleOf={titleOf}
          view={view}
          heading={view().kind === "all" ? `Activity — ${liveName()}` : "Activity"}
          projectTitle={projectTitle}
          onOpenCard={(p, id) => showCard({ project: p, id })}
          onClose={closeActivity}
        />
      </Show>
      {/* Keyed: each CardDetail belongs to one card for its whole life, so a save still in flight
          when it closes (or another card opens) lands in its own card, never in the next one. */}
      <Show when={openCard()} keyed>
        {(c) => <CardDetail
          project={c.project}
          id={c.id}
          onClose={() => showCard(null)}
          refreshSignal={() => detailTick()}
          viewer={viewer}
          titleOf={titleOf}
          readOnly={readOnly}
          onReopened={() => void refresh()}
          links={{
            repo: board.repoOf[c.project] ?? null,
            cardHref: (id) => location.pathname + cardSearch(location.search, { project: c.project, id }) + keptHash(),
            openCard: (id) => showCard({ project: c.project, id }),
          }}
          shareLink={wsMode ? undefined : cardShareLink(location.href, c.project, c.id, fingerprintOf(c.project))}
          assigneeChoices={() => assigneeChoices(projects().map((p) => p.title))}
        />}
      </Show>
    </Show>
  );
}

function AddCard(props: { col: string; project: string | null; choices: () => ProjectInfo[] }) {
  const [text, setText] = createSignal("");
  const [error, setError] = createSignal("");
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
    // The new card arrives via the reload its files' changes start. The box clears now, not once
    // addCard resolves: the card shows as soon as its card.md is reread, before addCard writes
    // row.toml and logs the event, and a title typed in that time mustn't be wiped. On a failure
    // the title comes back, unless something new was typed.
    setText("");
    setError("");
    try {
      await measured("add:total", () => addCard(t, props.col, title));
    } catch (err) {
      if (text() === "") setText(title);
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  return (
    <form class="add-card" onSubmit={submit}>
      <Show when={props.project === null}>
        <select class="add-card-project" aria-label="Board for the new card" required value={target() ? `p:${target()}` : ""} onChange={(e) => setPick(e.currentTarget.value)}>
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
      <Show when={error()}><p class="form-error" role="alert">{error()}</p></Show>
    </form>
  );
}

/** Name a new board and start it (`submit` returns an error to show, or null when done). */
function NewBoardForm(props: { submit: (name: string) => Promise<string | null>; onDone?: () => void }) {
  const [error, setError] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const submit = async (e: SubmitEvent) => {
    e.preventDefault();
    if (busy()) return;
    const input = (e.currentTarget as HTMLFormElement).elements.namedItem("board-name") as HTMLInputElement;
    setBusy(true);
    setError("");
    const err = await props.submit(input.value.trim() || "My Board");
    setBusy(false);
    if (err) setError(err);
    else props.onDone?.();
  };
  return (
    <form class="new-board-form" onSubmit={submit}>
      <input name="board-name" type="text" value="My Board" maxlength="80" aria-label="Board name" />
      <button type="submit" disabled={busy()}>Create board</button>
      <Show when={error()}><p class="form-error">{error()}</p></Show>
    </form>
  );
}

/** The keyboard shortcuts' help (`?`): a modal `<dialog>` like the card view. Esc, Close or a click on the
 *  backdrop closes it, and focus goes back to what had it (a focused card stays focused). */
function ShortcutsHelp(props: { onClose: () => void }) {
  let dlg!: HTMLDialogElement;
  let closeBtn!: HTMLButtonElement;
  let downOnBackdrop = false;
  const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  onMount(() => {
    dlg.showModal();
    closeBtn.focus();
  });
  onCleanup(() => {
    if (dlg.open) dlg.close();
    if (opener?.isConnected) opener.focus();
  });
  return (
    <dialog
      ref={dlg}
      class="shortcuts-dialog"
      aria-label="Keyboard shortcuts"
      onCancel={(e) => {
        e.preventDefault();
        props.onClose();
      }}
      onKeyDown={(e) => {
        if (e.key !== "Escape" || e.defaultPrevented) return;
        e.preventDefault();
        // Keep App's window Esc handler from also closing the Activity panel under the help.
        e.stopPropagation();
        props.onClose();
      }}
      onPointerDown={(e) => {
        downOnBackdrop = e.target === dlg;
      }}
      onClick={(e) => {
        if (e.target === dlg && downOnBackdrop) props.onClose();
        downOnBackdrop = false;
      }}
    >
      <div class="shortcuts-body">
        <h3>Keyboard shortcuts</h3>
        <dl class="shortcuts-list">
          <For each={SHORTCUTS}>
            {(s) => (
              <>
                <dt><For each={s.keys}>{(k) => <kbd>{k}</kbd>}</For></dt>
                <dd>{s.what}</dd>
              </>
            )}
          </For>
        </dl>
        <p class="shortcuts-note">{SHORTCUTS_LAYOUT_NOTE}</p>
        <button type="button" class="shortcuts-close" ref={closeBtn} onClick={() => props.onClose()}>Close</button>
      </div>
    </dialog>
  );
}

type AddBoardResult = { error: string; known?: string } | null;

/** The Add-board dialog: a link and this device's label for it (proposed from the link). */
function AddBoardDialog(props: {
  request: AddBoardRequest;
  isCurrent: () => boolean;
  saving: boolean;
  add: (link: string, slug: string) => Promise<AddBoardResult>;
  propose: (link: string) => Promise<string>;
  onAdded: (slug: string) => void;
  onSwitch: (slug: string) => void;
  onCancel: () => void;
}) {
  const routeBound = props.request.resolve !== undefined;
  const [link, setLink] = createSignal(props.request.link);
  const [slug, setSlug] = createSignal(props.request.slug);
  const [error, setError] = createSignal(props.request.error ?? "");
  const [known, setKnown] = createSignal<string | null>(null);
  const [saveStalled, setSaveStalled] = createSignal(false);
  const [inviteCopyMessage, setInviteCopyMessage] = createSignal("");
  createEffect(() => {
    setSaveStalled(false);
    setInviteCopyMessage("");
    if (!props.saving) return;
    const timer = setTimeout(() => setSaveStalled(true), 10_000);
    onCleanup(() => clearTimeout(timer));
  });
  const copyInvite = async () => {
    try {
      await navigator.clipboard.writeText(link());
      setInviteCopyMessage("Invite copied.");
    } catch {
      setInviteCopyMessage("Couldn't copy the invite.");
    }
  };
  const reload = () => {
    if (routeBound || window.confirm("Reloading will discard the invite you pasted. Copy it first if you want to keep it. Reload anyway?")) {
      location.reload();
    }
  };
  let labelEdited = false;
  const onLink = async (v: string) => {
    if (routeBound) return;
    setLink(v);
    setError("");
    setKnown(null);
    if (labelEdited) return;
    const proposed = await props.propose(v);
    if (props.isCurrent() && !props.saving && link() === v && !labelEdited) setSlug(proposed);
  };
  const submit = async (e: SubmitEvent) => {
    e.preventDefault();
    if (props.saving || !props.isCurrent()) return;
    const label = slug().trim();
    const err = await props.add(link(), label);
    if (!props.isCurrent()) return;
    if (err) {
      setError(err.error);
      setKnown(err.known ?? null);
      return;
    }
    props.onAdded(label);
  };
  return (
    <>
      <div class="add-board-backdrop" onClick={() => props.onCancel()} />
      <form class="add-board-dialog" role="dialog" aria-label="Add a board" onSubmit={submit}>
        <h3>Add a board</h3>
        <label>
          Link
          <input
            name="board-link"
            type="text"
            placeholder="https://…#… or a ticket"
            value={link()}
            readOnly={routeBound || props.saving}
            disabled={routeBound && props.saving}
            onInput={(e) => void onLink(e.currentTarget.value)}
          />
        </label>
        <label>
          Label on this device
          <input
            name="board-slug"
            type="text"
            maxlength="40"
            value={slug()}
            disabled={props.saving}
            onInput={(e) => {
              labelEdited = true;
              setSlug(e.currentTarget.value);
              setError("");
            }}
          />
        </label>
        <Show when={error()}>
          <p class="form-error">
            {error()}{" "}
            <Show when={known()}>
              {(k) => <button type="button" class="switch-to-board" disabled={props.saving} onClick={() => props.onSwitch(k())}>Open it</button>}
            </Show>
          </p>
        </Show>
        <div class="dialog-actions">
          <button type="submit" disabled={props.saving}>Add board</button>
          <button type="button" class="add-board-cancel" disabled={props.saving} onClick={() => props.onCancel()}>Cancel</button>
        </div>
        <Show when={saveStalled()}>
          <p role="status">Saving…</p>
          <Show when={!routeBound}>
            <button type="button" onClick={() => void copyInvite()}>Copy invite</button>
          </Show>
          <button type="button" onClick={reload}>Reload</button>
          <Show when={inviteCopyMessage()}>{(message) => <p role="status">{message()}</p>}</Show>
        </Show>
      </form>
    </>
  );
}

/** The first-board page's "Open a board link": adds the board under its proposed label. */
function OpenBoardLink(props: {
  add: (link: string, slug: string) => Promise<AddBoardResult>;
  propose: (link: string) => Promise<string>;
  onAdded: (slug: string) => void;
}) {
  const [link, setLink] = createSignal("");
  const [error, setError] = createSignal("");
  const open = async () => {
    setError("");
    const slug = await props.propose(link());
    const err = await props.add(link(), slug);
    if (err?.known) props.onAdded(err.known);
    else if (err) setError(err.error);
    else props.onAdded(slug);
  };
  return (
    <div class="open-board-link">
      <input
        name="board-link"
        type="text"
        placeholder="Open a board link…"
        aria-label="Open a board link"
        value={link()}
        onInput={(e) => setLink(e.currentTarget.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            void open();
          }
        }}
      />
      <button type="button" class="open-board-link-btn" onClick={() => void open()}>Open</button>
      <Show when={error()}><p class="form-error">{error()}</p></Show>
    </div>
  );
}
