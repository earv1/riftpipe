// A collaborative sketch on a card. Each page load is one writer that owns its own stroke log
// (`canvas.ts`), so peers append concurrently without ever racing on a shared file; every peer
// folds all writers' logs in the same Lamport order and draws the result.
import { createEffect, createSignal, onCleanup } from "solid-js";
import { list, read, watch, write } from "./fs.ts";
import { addAttachment, isoNow } from "./board.ts";
import {
  CANVAS_H,
  CANVAS_W,
  canvasDir,
  canvasPath,
  type CanvasRec,
  CanvasWriter,
  foldCanvas,
  hitStroke,
  maxClock,
  newWriterId,
  parseCanvas,
  type Stroke,
  toLogical,
  type UndoAction,
  undoMark,
  writerOf,
} from "./canvas.ts";

/** This page load's writer id: one stroke log per card, written only by this page. */
const PAGE_WRITER = newWriterId();

/** Logical-pixel radius of the eraser. */
const ERASER_RADIUS = 12;
/** Minimum gap between two writes of our own log while a stroke is in progress. */
const WRITE_EVERY_MS = 50;

/** Draw `strokes` onto `ctx` (logical 1600×1000 coordinates), skipping ids in `skip`. */
export function drawStrokes(ctx: CanvasRenderingContext2D, strokes: Stroke[], skip: Set<string> = new Set()): void {
  ctx.lineCap = "round";
  ctx.lineJoin = "round";
  for (const s of strokes) {
    if (skip.has(s.id)) continue;
    const p = s.p;
    if (p.length === 2) {
      ctx.fillStyle = s.c;
      ctx.beginPath();
      ctx.arc(p[0], p[1], s.w / 2, 0, Math.PI * 2);
      ctx.fill();
      continue;
    }
    ctx.strokeStyle = s.c;
    ctx.lineWidth = s.w;
    ctx.beginPath();
    ctx.moveTo(p[0], p[1]);
    for (let i = 2; i + 1 < p.length; i += 2) ctx.lineTo(p[i], p[i + 1]);
    ctx.stroke();
  }
}

/** Render the sketch on a white 1600×1000 canvas and return it as PNG bytes. */
export async function renderSketchPng(strokes: Stroke[]): Promise<Blob | null> {
  const off = document.createElement("canvas");
  off.width = CANVAS_W;
  off.height = CANVAS_H;
  const ctx = off.getContext("2d");
  if (!ctx) return null;
  ctx.fillStyle = "#ffffff";
  ctx.fillRect(0, 0, CANVAS_W, CANVAS_H);
  drawStrokes(ctx, strokes);
  return await new Promise((resolve) => off.toBlob(resolve, "image/png"));
}

export function Sketch(props: { cardId: string }) {
  // Other writers' logs, by writer id. Replaced (never mutated) so the render effect re-runs.
  const [files, setFiles] = createSignal<Map<string, CanvasRec[]>>(new Map());
  // Our own log is mutated in place; `tick` re-runs the render after each change.
  let own = new CanvasWriter(PAGE_WRITER);
  const [tick, setTick] = createSignal(0);
  const bump = () => setTick((n) => n + 1);
  const [undo, setUndo] = createSignal<UndoAction[]>([]);
  const [tool, setTool] = createSignal<"pen" | "eraser">("pen");
  const [color, setColor] = createSignal("#1e88e5");
  const [width, setWidth] = createSignal(4);
  const [preview, setPreview] = createSignal<Set<string>>(new Set());
  let canvas!: HTMLCanvasElement;
  let drawing: string | null = null; // id of the stroke in progress
  let erasing = false;

  const allRecs = (): CanvasRec[] => {
    tick();
    return [...files().values()].flat().concat(own.recs);
  };
  const visible = (): Stroke[] => foldCanvas(allRecs());

  // --- Throttled writes of our own log: one in flight, re-written if dirty, ≥50 ms apart.
  let inFlight = false;
  let dirty = false;
  let lastWrite = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const scheduleWrite = () => {
    dirty = true;
    void pump();
  };
  const pump = async (): Promise<void> => {
    if (inFlight || !dirty || own.recs.length === 0) return;
    const wait = lastWrite + WRITE_EVERY_MS - Date.now();
    if (wait > 0) {
      timer ??= setTimeout(() => {
        timer = undefined;
        void pump();
      }, wait);
      return;
    }
    inFlight = true;
    dirty = false;
    lastWrite = Date.now();
    const path = canvasPath(props.cardId, own.writer);
    const text = own.text();
    try {
      await write(path, text);
    } catch (e) {
      console.warn("sketch write failed:", e);
    } finally {
      inFlight = false;
    }
    void pump();
  };

  // --- Peers' logs: (re-)read one writer's file; only the newest read of a path lands.
  const readSeq = new Map<string, number>();
  const reread = async (path: string) => {
    const n = (readSeq.get(path) ?? 0) + 1;
    readSeq.set(path, n);
    const cardAtStart = props.cardId;
    const text = await read(path);
    if (readSeq.get(path) !== n || props.cardId !== cardAtStart) return;
    const w = writerOf(path);
    const next = new Map(files());
    if (text === null) next.delete(w);
    else next.set(w, parseCanvas(w, text));
    setFiles(next);
  };

  // Load (and reset) whenever the card changes.
  createEffect(() => {
    const id = props.cardId;
    own = new CanvasWriter(PAGE_WRITER);
    dirty = false;
    if (timer) clearTimeout(timer);
    timer = undefined;
    drawing = null;
    setUndo([]);
    setPreview(new Set<string>());
    setFiles(new Map());
    readSeq.clear();
    bump();
    void (async () => {
      for (const name of await list(canvasDir(id))) {
        if (!name.endsWith(".md") || name.startsWith(".")) continue;
        const path = `${canvasDir(id)}/${name}`;
        if (path === canvasPath(id, PAGE_WRITER)) continue;
        void reread(path);
      }
    })();
  });

  // Live: a peer's stroke lands as a merge of its own file.
  const off = watch((p) => {
    const dir = canvasDir(props.cardId) + "/";
    if (p.startsWith(dir) && p.endsWith(".md") && p !== canvasPath(props.cardId, PAGE_WRITER)) void reread(p);
  });
  onCleanup(() => {
    off();
    if (timer) clearTimeout(timer);
  });

  // Render on every change.
  createEffect(() => {
    const strokes = visible();
    const skip = preview();
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    ctx.clearRect(0, 0, CANVAS_W, CANVAS_H);
    drawStrokes(ctx, strokes, skip);
    const shown = strokes.filter((s) => !skip.has(s.id));
    canvas.setAttribute("data-strokes", String(shown.length));
    canvas.setAttribute("data-stroke-ids", shown.map((s) => s.id).join(","));
  });

  const at = (e: PointerEvent): [number, number] => toLogical(e.offsetX, e.offsetY, canvas.clientWidth, canvas.clientHeight);

  const eraseAt = (x: number, y: number) => {
    const hit = visible().filter((s) => hitStroke(s, x, y, ERASER_RADIUS)).map((s) => s.id);
    const cur = preview();
    if (hit.every((id) => cur.has(id))) return;
    setPreview(new Set([...cur, ...hit]));
  };

  const onDown = (e: PointerEvent) => {
    if (e.button !== 0) return;
    canvas.setPointerCapture(e.pointerId);
    const [x, y] = at(e);
    if (tool() === "pen") {
      drawing = own.begin(color(), width(), x, y, maxClock(allRecs())).id;
      bump();
      scheduleWrite();
    } else {
      erasing = true;
      eraseAt(x, y);
    }
  };
  const onMove = (e: PointerEvent) => {
    const [x, y] = at(e);
    if (drawing) {
      if (own.extend(drawing, x, y)) {
        bump();
        scheduleWrite();
      }
    } else if (erasing) {
      eraseAt(x, y);
    }
  };
  const onUp = () => {
    if (drawing) {
      const id = drawing;
      drawing = null;
      scheduleWrite();
      setUndo([...undo(), { kind: "stroke", id }]);
    } else if (erasing) {
      erasing = false;
      const ids = [...preview()];
      if (ids.length) {
        own.mark("x", ids, maxClock(allRecs()));
        bump();
        scheduleWrite();
        setUndo([...undo(), { kind: "erase", ids }]);
      }
      setPreview(new Set<string>());
    }
  };

  const onUndo = () => {
    const stack = undo();
    const a = stack[stack.length - 1];
    if (!a) return;
    setUndo(stack.slice(0, -1));
    const m = undoMark(a);
    own.mark(m.k, m.of, maxClock(allRecs()));
    bump();
    scheduleWrite();
  };

  const onExport = async () => {
    const blob = await renderSketchPng(visible());
    if (!blob) return;
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `sketch-${props.cardId}.png`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  };

  // Save the current sketch to the card: a `.png` attachment, which reaches peers as a
  // tile-merged image.
  const [saving, setSaving] = createSignal(false);
  const onSave = async () => {
    setSaving(true);
    try {
      const blob = await renderSketchPng(visible());
      if (!blob) return;
      await addAttachment(props.cardId, `sketch-${isoNow()}.png`, new Uint8Array(await blob.arrayBuffer()));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div class="sketch">
      <div class="sketch-toolbar">
        <button
          class="sketch-tool-pen"
          classList={{ active: tool() === "pen" }}
          type="button"
          onClick={() => setTool("pen")}
        >
          Pen
        </button>
        <button
          class="sketch-tool-eraser"
          classList={{ active: tool() === "eraser" }}
          type="button"
          onClick={() => setTool("eraser")}
        >
          Eraser
        </button>
        <input
          class="sketch-color"
          type="color"
          value={color()}
          title="Colour"
          onInput={(e) => setColor(e.currentTarget.value)}
        />
        <input
          class="sketch-width"
          type="range"
          min={1}
          max={24}
          value={width()}
          title="Width"
          onInput={(e) => setWidth(Number(e.currentTarget.value))}
        />
        <button class="sketch-undo" type="button" disabled={undo().length === 0} onClick={onUndo}>
          Undo
        </button>
        <button class="sketch-export" type="button" onClick={() => void onExport()}>
          Export PNG
        </button>
        <button class="sketch-save" type="button" disabled={saving()} onClick={() => void onSave()}>
          Save to card
        </button>
      </div>
      <canvas
        ref={canvas}
        class="sketch-canvas"
        width={CANVAS_W}
        height={CANVAS_H}
        data-strokes="0"
        data-stroke-ids=""
        onPointerDown={onDown}
        onPointerMove={onMove}
        onPointerUp={onUp}
        onPointerCancel={onUp}
      />
    </div>
  );
}
