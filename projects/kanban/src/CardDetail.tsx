import { createSignal, createEffect, For, onCleanup, onMount, Show } from "solid-js";
import {
  getCardDetail,
  getArchivedCardDetail,
  unarchiveCard,
  patchCard,
  editCard,
  setTags,
  normalizeTag,
  isValidTag,
  UNGROOMED,
  addComment,
  deleteCard,
  deleteComment,
  addAttachment,
  deleteAttachment,
  readAttachment,
  isInlineImageName,
  mimeOf,
  appendImageLink,
  attachmentTooLarge,
  notSyncedNote,
  sanitizeFileName,
  watch,
  cardHistory,
  commentWho,
  eventInCardScope,
  historyEvents,
  startHistory,
  absoluteTime,
  historyNow,
  isoFromFileStamp,
  relativeTime,
  type CardDetail as CardDetailT,
  type Viewer,
} from "./api.ts";
import { EventRow } from "./ActivityPanel.tsx";
import { hasSketch, isSketchOf, Sketch } from "./Sketch.tsx";
import { caretFromClick, type CardLinks, Markdown } from "./Markdown.tsx";
import { setSubtaskDone, setSubtaskDoneMatching } from "./subtasks.ts";
import { cardAccess } from "./archive.ts";

/** One attachment: an image preview (for image types), a download link and (for a writer) a delete
 *  button. The bytes are re-read when THIS file changes (a peer's merged edit shows up live) — not
 *  on every board refresh, which would re-read every attachment per keystroke and flicker. */
function AttachmentView(props: {
  project: string;
  cardId: string;
  path: string;
  name: string;
  canInsert: boolean;
  canDelete: boolean;
  onInsert: () => void;
  onDeleted: () => void;
}) {
  const [url, setUrl] = createSignal<string | null>(null);
  let current: string | null = null;
  const swap = (next: string | null) => {
    if (current) URL.revokeObjectURL(current);
    current = next;
    setUrl(next);
  };
  let seq = 0;
  const reload = async (path: string) => {
    const n = ++seq;
    const bytes = await readAttachment(props.project, path);
    if (n !== seq || path !== props.path) return; // a newer read (or path) won
    swap(bytes ? URL.createObjectURL(new Blob([new Uint8Array(bytes)], { type: mimeOf(props.name) })) : null);
  };
  createEffect(() => void reload(props.path));
  const off = watch((p) => {
    if (p === props.path) void reload(props.path);
  });
  onCleanup(() => {
    off();
    swap(null);
  });
  return (
    <div class="attachment">
      <Show when={isInlineImageName(props.name) && url()}>
        {/* An undecodable image (kept locally, not synced) shows as just its name. */}
        <img class="attachment-img" src={url()!} alt={props.name} onError={(e) => (e.currentTarget.style.display = "none")} onLoad={(e) => (e.currentTarget.style.display = "")} />
      </Show>
      <div class="attachment-row">
        <a class="attachment-name" download={props.name} href={url() ?? undefined}>
          {props.name}
        </a>
        <Show when={props.canInsert}>
          <button class="attachment-insert" type="button" title="Show this image in the description" onClick={() => props.onInsert()}>Insert</button>
        </Show>
        <Show when={props.canDelete}>
          <button
            class="attachment-delete"
            type="button"
            title="Delete attachment"
            onClick={() => void (async () => {
              if (!confirm(`Delete attachment ${props.name}? This syncs to everyone.`)) return;
              try { await deleteAttachment(props.project, props.cardId, props.name); } catch (e) { alert(e instanceof Error ? e.message : String(e)); }
              props.onDeleted();
            })()}
          >
            Delete
          </button>
        </Show>
      </div>
    </div>
  );
}

export function CardDetail(props: {
  project: string;
  id: string;
  onClose: () => void;
  refreshSignal: () => number;
  viewer: () => Viewer;
  titleOf: (id: string) => string;
  /** View-only (a link-holder on a Viewer board): nothing here may write. */
  readOnly?: () => boolean;
  /** After Reopen brought this archived card back: the app refreshes the board. */
  onReopened?: () => void;
  /** Where the text's card ids, PRs and commits lead. */
  links?: CardLinks;
  /** The names the assignee picker offers (`assigneeChoices`: everyone + this device's boards); free text is allowed too. */
  assigneeChoices?: () => string[];
  /** This card's share link (no board secret in it): the "Copy link" button copies it. */
  shareLink?: string;
}) {
  /** View-only for this viewer (a link-holder on a Viewer board): no write at all, no Reopen. */
  const viewerOnly = () => props.readOnly?.() ?? false;
  /** The card is in the board's archive (archive/<id>/): shown read-only, Reopen for writers. */
  const [archived, setArchived] = createSignal(false);
  const [archivedAt, setArchivedAt] = createSignal<string | null>(null);
  /** Nothing here may write: Viewer mode, or an archived card. The one read-only switch every
   *  control below checks. */
  const ro = () => cardAccess(viewerOnly(), archived()).readOnly;
  /** "Copied" shows for a moment after a copy. */
  const [copied, setCopied] = createSignal(false);
  let copiedTimer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(copiedTimer));
  const copyLink = async () => {
    const link = props.shareLink;
    if (!link) return;
    try {
      await navigator.clipboard.writeText(link);
    } catch {
      // No clipboard here (or it was refused): hand the link over to copy by hand.
      prompt("Copy this card's link:", link);
      return;
    }
    setCopied(true);
    clearTimeout(copiedTimer);
    copiedTimer = setTimeout(() => setCopied(false), 2000);
  };
  /** The history events that can concern this card (its own board's). */
  const scopedEvents = () => historyEvents().filter((e) => eventInCardScope(e, props.project));
  const [detail, setDetail] = createSignal<CardDetailT | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [notFound, setNotFound] = createSignal(false);

  // Local editable text — kept separate from server detail so a remote
  // update never clobbers what the user is mid-typing.
  const [title, setTitle] = createSignal("");
  const [description, setDescription] = createSignal("");

  // Focus flags: while a field is focused we don't overwrite its local value.
  let titleFocused = false;
  let descFocused = false;

  const [comment, setComment] = createSignal("");
  // Upload problems to show under the file picker (too large, not synced, storage errors).
  const [attachNotes, setAttachNotes] = createSignal<string[]>([]);
  // The History section reads the shared history store; start it on first use.
  onMount(() => startHistory());

  // Description writes (typed text, ticks) run one at a time, in order. While any is queued or
  // running, or one started after a load began, that load's stored text is older than what's
  // being written: it doesn't replace the local text (that could undo a tick, and a save made
  // after it would store the old text). The last write to finish reloads.
  let descWrites = 0;
  let descWritesStarted = 0;
  let descChain: Promise<unknown> = Promise.resolve();
  function writeDescription<T>(write: () => Promise<T>): Promise<T> {
    descWrites++;
    descWritesStarted++;
    const run = descChain.then(write);
    descChain = run.catch(() => {});
    return run.finally(() => {
      if (--descWrites === 0) void load();
    });
  }

  const load = async () => {
    const writesBefore = descWritesStarted;
    const live = await getCardDetail(props.project, props.id);
    const arch = live === null ? await getArchivedCardDetail(props.project, props.id) : null;
    const d = live ?? arch;
    setArchived(arch !== null);
    setArchivedAt(arch?.archivedAt ?? null);
    setLoading(false);
    if (!d) {
      setNotFound(true);
      setDetail(null);
      return;
    }
    setNotFound(false);
    setDetail(d);
    // Only seed local fields if the user isn't actively editing them.
    if (!titleFocused) setTitle(d.title);
    if (!descFocused && descWrites === 0 && descWritesStarted === writesBefore) setDescription(d.description);
  };

  // Initial load + re-fetch whenever the id or the refresh tick changes.
  createEffect(() => {
    props.id;
    props.refreshSignal();
    void load();
  });

  // Live save — NO debounce. Each field keeps at most one request in flight and
  // immediately re-saves the newest value when that request lands, so keystrokes
  // stream out as fast as the round-trips allow (not "only when you stop"), and
  // a slower older request can never overwrite a newer one.
  function liveSaver(key: "title" | "description", value: () => string) {
    let inFlight = false;
    let dirty = false;
    const run = async () => {
      if (ro()) return;
      if (inFlight) {
        dirty = true; // the in-flight loop will pick up the newer value
        return;
      }
      inFlight = true;
      try {
        do {
          dirty = false;
          // The card can turn read-only between saves (archived on another device; the next
          // load sees it): stop saving then.
          if (ro()) break;
          if (key === "title") await patchCard(props.project, props.id, { title: value() });
          else await writeDescription(() => patchCard(props.project, props.id, { description: value() }));
        } while (dirty);
      } catch {
        // patchCard refused (the card's card.md is gone: archived or deleted): show what is there now.
        void load();
      } finally {
        inFlight = false;
      }
    };
    return () => void run();
  }

  const saveTitle = liveSaver("title", title);
  const saveDescription = liveSaver("description", description);

  const [editing, setEditing] = createSignal(false);
  // A card that turns read-only mid-edit (archived on another device) ends the edit: the editor
  // goes (it unmounts without a blur), and loads show the stored text again.
  createEffect(() => {
    if (!ro()) return;
    setEditing(false);
    descFocused = false;
  });
  let descEl: HTMLTextAreaElement | undefined;
  /** Open the editor. With no `caret`, at the top, where the reader was, not scrolled to the end;
   *  with one (a click in the rendered text), there. */
  const startEdit = (caret?: number) => {
    if (ro()) return;
    setEditing(true);
    requestAnimationFrame(() => {
      if (!descEl) return;
      if (caret === undefined) {
        descEl.focus({ preventScroll: true });
        descEl.setSelectionRange(0, 0);
        descEl.scrollTop = 0;
        return;
      }
      // Selected before focus, so focusing scrolls the textarea to the caret.
      descEl.setSelectionRange(caret, caret);
      descEl.focus();
    });
  };

  /** A click in the rendered description edits it, unless the click is on something that acts
   *  (a link, an image, a button, a task checkbox) or ends a drag that selected text. */
  const onDescriptionClick = (e: MouseEvent) => {
    if (ro() || e.button !== 0) return;
    const target = e.target as Element;
    if (target.closest("a, button, input, img, label, select, textarea, summary, [role=button]")) return;
    const view = e.currentTarget as HTMLElement;
    const sel = getSelection();
    if (sel && !sel.isCollapsed && view.contains(sel.anchorNode)) return;
    startEdit(caretFromClick(e, view, description()));
  };
  let descBox: HTMLDivElement | undefined;
  const stopEdit = () => {
    setEditing(false);
    void saveDescription();
    // Keyboard users land back on the text they were editing.
    requestAnimationFrame(() => descBox?.focus({ preventScroll: true }));
  };

  /** A tick shows at once, and is written by applying it to the description stored when the
   *  write runs (the item found by its index and text in the text the reader saw), through the
   *  edit path: an edit synced in but not yet loaded, or a tick still being written, is kept. */
  const toggleSubtask = (index: number, done: boolean) => {
    if (ro()) return;
    const seen = description();
    setDescription(setSubtaskDone(seen, index, done));
    void writeDescription(() =>
      editCard(props.project, props.id, { description: (stored) => setSubtaskDoneMatching(stored, seen, index, done) })
    ).catch((e) => alert(e instanceof Error ? e.message : String(e)));
  };

  // The sketch canvas is shown on demand; it starts shown when the card has a sketch (a stroke
  // log from any writer), and opens when one arrives.
  const [sketchShown, setSketchShown] = createSignal(false);
  onMount(() => void hasSketch(props.project, props.id).then((has) => { if (has) setSketchShown(true); }));
  onCleanup(watch((p) => { if (isSketchOf(p, props.project, props.id)) setSketchShown(true); }));

  const onTitleInput = (el: HTMLTextAreaElement) => {
    // A title is one line: a pasted newline becomes a space.
    if (/[\r\n]/.test(el.value)) el.value = el.value.replace(/\r?\n|\r/g, " ");
    const v = el.value;
    setTitle(v);
    saveTitle();
  };

  const onDescInput = (v: string) => {
    setDescription(v);
    saveDescription();
  };

  const changeTags = async (add: string[], remove: string[]) => {
    if (ro()) return;
    try { await setTags(props.project, props.id, add, remove); } catch (e) { alert(e instanceof Error ? e.message : String(e)); }
    void load();
  };

  /** Assign the card to `name` (cleaned by `editCard`), or unassign it (null). */
  const changeAssignee = async (name: string | null) => {
    if (ro()) return;
    try { await editCard(props.project, props.id, { assignee: name }); } catch (e) { alert(e instanceof Error ? e.message : String(e)); }
    void load();
  };

  const onDeleteCard = async () => {
    if (ro()) return;
    if (!confirm("Delete this card, its comments and attachments? This syncs to everyone.")) return;
    try {
      await deleteCard(props.project, props.id);
    } catch (e) {
      alert(e instanceof Error ? e.message : String(e));
      return void load();
    }
    props.onClose();
  };
  const [reopening, setReopening] = createSignal(false);
  /** Reopen this archived card (to the first column that isn't Done); it turns editable here. */
  const reopen = async () => {
    if (!cardAccess(viewerOnly(), archived()).reopen || reopening()) return;
    setReopening(true);
    try {
      await unarchiveCard(props.project, props.id);
    } catch (e) {
      alert(e instanceof Error ? e.message : String(e));
    } finally {
      setReopening(false);
    }
    await load();
    props.onReopened?.();
  };

  const submitComment = async (e: Event) => {
    e.preventDefault();
    if (ro()) return;
    const text = comment().trim();
    if (!text) return;
    setComment("");
    await addComment(props.project, props.id, text);
    // Refresh to pick up the new comment (peers see it via SSE too).
    void load();
  };

  let dlg!: HTMLDialogElement;
  let downOnBackdrop = false;
  const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  onMount(() => dlg.showModal());
  onCleanup(() => {
    if (dlg.open) dlg.close();
    if (opener?.isConnected) opener.focus();
  });

  return (
    <dialog
      ref={dlg}
      class="drawer card-modal"
      aria-label={title() || "Card"}
      onCancel={(e) => {
        e.preventDefault();
        props.onClose();
      }}
      onKeyDown={(e) => {
        if (e.key !== "Escape" || e.defaultPrevented) return;
        e.preventDefault();
        // Keep App's window Esc handler from also closing the Activity panel under the card.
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
      {/* The close button's bar: in the top corner, and kept in view on a phone (styles.css). */}
      <div class="card-modal-bar">
        <button class="drawer-close" type="button" aria-label="Close card" title="Close (Esc)" onClick={() => props.onClose()}>
          ×
        </button>
      </div>
      <div class="card-modal-body">
        <Show
          when={!loading()}
          fallback={<div class="drawer-loading">loading…</div>}
        >
          <Show
            when={!notFound()}
            fallback={
              <div class="drawer-notfound">
                <p>not found</p>
                <button type="button" onClick={() => props.onClose()}>
                  Close
                </button>
              </div>
            }
          >
            <header class="card-head">
              {/* A one-row textarea that grows with the title (field-sizing), so a long title wraps
                  instead of being cut off; Enter ends the edit. */}
              <textarea
                class="detail-title"
                rows={1}
                aria-label="Card title"
                value={title()}
                readOnly={ro()}
                onFocus={() => (titleFocused = true)}
                onBlur={() => {
                  titleFocused = false;
                  void saveTitle();
                }}
                onKeyDown={(e) => {
                  if (e.key !== "Enter") return;
                  e.preventDefault();
                  e.currentTarget.blur();
                }}
                onInput={(e) => onTitleInput(e.currentTarget)}
              />

              <div class="detail-meta">
                <span class="detail-column">{detail()?.column}</span>
                <Show when={archived()}>
                  <span class="detail-archived" title={archivedAt() ? `Archived ${absoluteTime(archivedAt()!)}` : "Archived"}>
                    Archived · read-only
                  </span>
                  <Show when={cardAccess(viewerOnly(), archived()).reopen}>
                    <button type="button" class="detail-reopen" disabled={reopening()} onClick={() => void reopen()}>
                      Reopen
                    </button>
                  </Show>
                </Show>
                <Show when={props.shareLink}>
                  <button
                    type="button"
                    class="copy-card-link"
                    classList={{ copied: copied() }}
                    title="Copy a link to this card (it opens on devices that have this board)"
                    onClick={() => void copyLink()}
                  >
                    {copied() ? "Copied ✓" : "Copy link"}
                  </button>
                  <span class="visually-hidden" role="status">{copied() ? "Link copied" : ""}</span>
                </Show>
              </div>
            </header>

            <div class="card-main">
              <div class="detail-section-head">
                <h3 class="detail-label">Description</h3>
                <Show when={!ro() && !editing()}>
                  <button type="button" class="detail-edit" onClick={() => startEdit()}>Edit</button>
                </Show>
                <Show when={!ro() && editing()}>
                  <button type="button" class="detail-edit-done" onClick={stopEdit}>Done editing</button>
                </Show>
              </div>
              <Show
                when={!ro() && editing()}
                fallback={
                  <Show
                    when={description().trim() !== ""}
                    fallback={
                      <Show when={!ro()} fallback={<p class="detail-description-empty">No description.</p>}>
                        <button type="button" class="detail-description-empty detail-description-add" onClick={() => startEdit()}>
                          Add a description…
                        </button>
                      </Show>
                    }
                  >
                    {/* A writer edits by clicking the text (or Enter on it): see onDescriptionClick. */}
                    <div
                      ref={descBox}
                      class="detail-description-box"
                      classList={{ editable: !ro() }}
                      role={ro() ? undefined : "group"}
                      aria-label={ro() ? undefined : "Description: press Enter to edit"}
                      tabIndex={ro() ? undefined : 0}
                      onClick={onDescriptionClick}
                      onKeyDown={(e) => {
                        if (ro() || e.key !== "Enter" || e.target !== e.currentTarget) return;
                        e.preventDefault();
                        startEdit(description().length);
                      }}
                    >
                      <Markdown
                        class="detail-description-view"
                        description
                        text={description()}
                        project={props.project}
                        cardId={props.id}
                        links={props.links}
                        onToggleTask={ro() ? undefined : toggleSubtask}
                      />
                    </div>
                  </Show>
                }
              >
                <textarea
                  ref={descEl}
                  class="detail-description"
                  value={description()}
                  readOnly={ro()}
                  onFocus={() => (descFocused = true)}
                  onBlur={() => {
                    descFocused = false;
                    void saveDescription();
                  }}
                  onInput={(e) => onDescInput(e.currentTarget.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Escape") {
                      e.preventDefault();
                      stopEdit();
                    }
                  }}
                />
              </Show>

              <Show when={!archived()}>
                <div class="detail-section-head">
                  <h3 class="detail-label" id="sketch-label">Sketch</h3>
                  <button
                    type="button"
                    class="sketch-toggle"
                    aria-expanded={sketchShown()}
                    aria-controls="card-sketch"
                    onClick={() => setSketchShown(!sketchShown())}
                  >
                    {sketchShown() ? "Hide" : "Show"}
                  </button>
                </div>
                <Show when={sketchShown()}>
                  <div id="card-sketch" role="group" aria-labelledby="sketch-label">
                    <Sketch project={props.project} cardId={props.id} />
                  </div>
                </Show>
              </Show>

              <h3 class="detail-label">Comments</h3>
              <div class="comments">
                <For
                  each={detail()?.comments ?? []}
                  fallback={<div class="comments-empty">No comments yet.</div>}
                >
                  {(c) => (
                    <div class="comment">
                      <div class="comment-head">
                        {/* Named as History names its comment.add (stored authors are "anon" from the web UI). */}
                        <span class="comment-author">{commentWho(scopedEvents(), c.id, props.viewer()) ?? c.author}</span>
                        <time class="comment-ts" datetime={isoFromFileStamp(c.ts)} title={absoluteTime(isoFromFileStamp(c.ts))}>
                          {relativeTime(isoFromFileStamp(c.ts), historyNow())}
                        </time>
                        <Show when={!ro()}>
                          <button
                            class="comment-delete"
                            type="button"
                            title="Delete comment"
                            onClick={() => void (async () => {
                              if (!confirm("Delete this comment? This syncs to everyone.")) return;
                              try { await deleteComment(props.project, props.id, c.id); } catch (e) { alert(e instanceof Error ? e.message : String(e)); }
                              void load();
                            })()}
                          >
                            Delete
                          </button>
                        </Show>
                      </div>
                      <Markdown class="comment-text" text={c.text} project={props.project} cardId={props.id} links={props.links} />
                    </div>
                  )}
                </For>
              </div>

              <Show when={!ro()}>
                <form class="add-comment" onSubmit={submitComment}>
                  <textarea
                    aria-label="Add a comment"
                    placeholder="Add a comment…"
                    value={comment()}
                    onInput={(e) => setComment(e.currentTarget.value)}
                  />
                  <button type="submit">Comment</button>
                </form>
              </Show>
            </div>

            <aside class="card-side">
              <h3 class="detail-label">Assignee</h3>
              <div class="detail-assignee">
                <Show when={detail()?.assignee} fallback={<Show when={ro()}><span class="assignee-none">Nobody</span></Show>}>
                  {(a) => (
                    <span class="assignee-chip">
                      @{a()}
                      <Show when={!ro()}>
                        <button type="button" class="assignee-remove" title={`Unassign ${a()}`} onClick={() => void changeAssignee(null)}>×</button>
                      </Show>
                    </span>
                  )}
                </Show>
                <Show when={!ro()}>
                  <input
                    class="assignee-input"
                    type="text"
                    list={`assignee-choices-${props.id}`}
                    aria-label="Assign to"
                    placeholder={detail()?.assignee ? "reassign…" : "assign to…"}
                    onKeyDown={(e) => {
                      if (e.key !== "Enter") return;
                      e.preventDefault();
                      const v = e.currentTarget.value;
                      if (v.trim() === "") return;
                      e.currentTarget.value = "";
                      void changeAssignee(v);
                    }}
                    onInput={(e) => {
                      // A name picked from the list (not typed) assigns at once.
                      const v = e.currentTarget.value;
                      const kind = (e as InputEvent).inputType; // a pick: insertReplacementText (or no type, Safari)
                      if (kind !== undefined && kind !== "insertReplacementText") return;
                      if (!(props.assigneeChoices?.() ?? []).includes(v)) return;
                      e.currentTarget.value = "";
                      void changeAssignee(v);
                    }}
                  />
                  <datalist id={`assignee-choices-${props.id}`}>
                    <For each={props.assigneeChoices?.() ?? []}>{(n) => <option value={n} />}</For>
                  </datalist>
                </Show>
              </div>

              <h3 class="detail-label">Tags</h3>
              <div class="detail-tags">
                <For each={detail()?.tags ?? []}>
                  {(t) => (
                    <span classList={{ "tag-chip": true, ungroomed: t === UNGROOMED }}>
                      #{t}
                      <Show when={!ro()}>
                        <button type="button" class="tag-remove" title={`Remove #${t}`} onClick={() => void changeTags([], [t])}>×</button>
                      </Show>
                    </span>
                  )}
                </For>
                <Show when={!ro() && (detail()?.tags ?? []).includes(UNGROOMED)}>
                  <button type="button" class="groom-btn" onClick={() => void changeTags([], [UNGROOMED])}>Mark groomed</button>
                </Show>
                <Show when={!ro()}>
                  <input
                    class="tag-input"
                    type="text"
                    aria-label="Add a tag"
                    placeholder="add tag…"
                    onKeyDown={(e) => {
                      if (e.key !== "Enter") return;
                      e.preventDefault();
                      const t = normalizeTag(e.currentTarget.value);
                      if (!isValidTag(t)) return;
                      e.currentTarget.value = "";
                      void changeTags([t], []);
                    }}
                  />
                </Show>
              </div>

              <h3 class="detail-label">Attachments</h3>
              <div class="attachments">
                {/* Keyed by path (a string), so a refresh re-reads bytes without remounting. */}
                <For
                  each={(detail()?.attachments ?? []).map((a) => a.path)}
                  fallback={<div class="attachments-empty">No attachments.</div>}
                >
                  {(path) => {
                    const name = path.slice(path.lastIndexOf("/") + 1);
                    return (
                      <AttachmentView
                        project={props.project}
                        cardId={props.id}
                        path={path}
                        name={name}
                        canInsert={!ro() && isInlineImageName(name)}
                        canDelete={!ro()}
                        onInsert={() => onDescInput(appendImageLink(description(), name))}
                        onDeleted={() => void load()}
                      />
                    );
                  }}
                </For>
                <Show when={!ro()}>
                  <div class="attach-field">
                    <label class="attach-label" for="card-attach-input">Attach files</label>
                    <input
                      id="card-attach-input"
                      class="attach-input"
                      type="file"
                      multiple
                      onChange={(e) => {
                        const input = e.currentTarget;
                        const files = [...(input.files ?? [])];
                        void (async () => {
                          const notes: string[] = [];
                          for (const f of files) {
                            // Refuse before reading a file that can't sync anyway.
                            const tooLarge = attachmentTooLarge(sanitizeFileName(f.name), f.size);
                            if (tooLarge) {
                              notes.push(tooLarge);
                              continue;
                            }
                            try {
                              const r = await addAttachment(props.project, props.id, f.name, new Uint8Array(await f.arrayBuffer()));
                              if (!r.synced) notes.push(notSyncedNote(r.name));
                            } catch (err) {
                              notes.push(`${f.name}: couldn't be stored (${err instanceof Error ? err.message : String(err)})`);
                            }
                          }
                          setAttachNotes(notes);
                          input.value = "";
                          void load();
                        })();
                      }}
                    />
                  </div>
                </Show>
                <For each={attachNotes()}>{(n) => <div class="attach-note">{n}</div>}</For>
              </div>

              {/* Reads only the history store: live, independent of refreshSignal. */}
              <h3 class="detail-label">History</h3>
              <ol class="card-history">
                <For
                  each={cardHistory(scopedEvents(), props.id)}
                  fallback={<li class="event-empty">No history yet.</li>}
                >
                  {(ev) => <EventRow event={ev} viewer={props.viewer()} titleOf={props.titleOf} inCard={true} />}
                </For>
              </ol>

              {/* Destructive and rare: last, and quiet until hovered or focused. */}
              <Show when={!ro()}>
                <button class="card-delete" type="button" onClick={() => void onDeleteCard()}>
                  Delete card
                </button>
              </Show>
            </aside>
          </Show>
        </Show>
      </div>
    </dialog>
  );
}
