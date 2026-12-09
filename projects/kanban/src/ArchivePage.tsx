// The archive page (?archive=1): the live board's archived cards, newest first, a search box, and
// Reopen; a title opens the card read-only in CardDetail. Loads only while open (the board itself
// reads just the archive's count), and again only when the archive changes.
import { createEffect, createMemo, createSignal, For, onCleanup, Show } from "solid-js";
import { absoluteTime, listArchive, unarchiveCard, watch } from "./api.ts";
import { ARCHIVE_DIR, cardAccess, matchesArchiveSearch, type ArchivedCard } from "./archive.ts";

export function ArchivePage(props: {
  project: string;
  readOnly: () => boolean;
  withActivity: () => boolean;
  onBack: () => void;
  onChanged: () => void;
  /** Open archived card `id` in the card pop-up (read-only there: CardDetail). */
  onOpen: (id: string) => void;
  /** The URL that opens archived card `id` (the title link's href). */
  cardHref: (id: string) => string;
}) {
  const [cards, setCards] = createSignal<ArchivedCard[] | null>(null);
  const [query, setQuery] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  let seq = 0;
  const load = async () => {
    const n = ++seq;
    let list: ArchivedCard[] = [];
    try { list = await listArchive(props.project); } catch { /* storage unavailable: show none */ }
    if (n === seq) setCards(list);
  };
  createEffect(() => {
    props.project;
    void load();
  });
  // Reload on a change under archive/, or a late edit under tickets/<archived id>/; not on every
  // board change.
  onCleanup(watch((p) => {
    if (p.startsWith(`${ARCHIVE_DIR}/`) || (cards() ?? []).some((c) => p.startsWith(`tickets/${c.id}/`))) void load();
  }));
  const shown = createMemo(() => (cards() ?? []).filter((c) => matchesArchiveSearch(c, query())));
  const reopen = async (c: ArchivedCard) => {
    if (!cardAccess(props.readOnly(), true).reopen || busy()) return;
    setBusy(true);
    try {
      await unarchiveCard(props.project, c.id);
    } catch (e) {
      alert(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
    props.onChanged();
    void load();
  };
  return (
    <section classList={{ "archive-page": true, "with-activity": props.withActivity() }} aria-label="Archive">
      <header class="archive-head">
        <button type="button" class="archive-back" onClick={() => props.onBack()}>← Board</button>
        <h2 class="archive-heading">Archive <span class="archive-count">({cards()?.length ?? 0})</span></h2>
        <input
          class="archive-search"
          type="search"
          placeholder="Search the archive…"
          aria-label="Search the archive"
          value={query()}
          onInput={(e) => setQuery(e.currentTarget.value)}
        />
      </header>
      <Show when={cards() !== null} fallback={<p class="archive-loading">loading…</p>}>
        <Show
          when={(cards() ?? []).length > 0}
          fallback={<p class="archive-empty">No archived cards. “Archive done cards” in the Done column moves finished cards here.</p>}
        >
          <Show when={shown().length > 0} fallback={<p class="archive-nomatch">No archived card matches “{query()}”.</p>}>
            <ul class="archive-list">
              <For each={shown()}>
                {(c) => (
                  <li class="archive-item">
                    <a
                      class="archive-title archive-open"
                      href={props.cardHref(c.id)}
                      onClick={(e) => { e.preventDefault(); props.onOpen(c.id); }}
                    >
                      {c.title}
                    </a>
                    <code class="archive-id">{c.id}</code>
                    <Show when={c.tags.length > 0}>
                      <span class="archive-tags"><For each={c.tags}>{(t) => <span class="tag-chip">#{t}</span>}</For></span>
                    </Show>
                    <Show when={c.archivedAt}>
                      {(at) => <span class="archive-date" title={absoluteTime(at())}>archived {new Date(at()).toLocaleDateString()}</span>}
                    </Show>
                    <Show when={cardAccess(props.readOnly(), true).reopen}>
                      <button type="button" class="archive-reopen" disabled={busy()} onClick={() => void reopen(c)}>Reopen</button>
                    </Show>
                  </li>
                )}
              </For>
            </ul>
          </Show>
        </Show>
      </Show>
    </section>
  );
}
