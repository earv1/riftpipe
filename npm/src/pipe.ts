// The `--pipe` editor-stream protocol (DESIGN.md §15): riftpipe as a CRDT
// sync daemon reading local edits on stdin and writing remote edits on
// stdout, both as line-delimited JSON in char-offset coordinates.

import { spawnRiftpipe } from "./process.js";

/** One edit, exactly as the wire carries it (serde: tag "op", lowercase). */
export type EditOp =
  | { op: "snapshot"; text: string }
  | { op: "insert"; pos: number; text: string }
  | { op: "delete"; pos: number; len: number };

/** A local edit sent to the daemon. `ack` (protocol v2) = seq of the last batch applied. */
export type LocalOp =
  | { op: "snapshot"; text: string; ack?: number }
  | { op: "insert"; pos: number; text: string; ack?: number }
  | { op: "delete"; pos: number; len: number; ack?: number };

/** Protocol v2 daemon output (DESIGN.md §15). */
export type CoreMsg =
  | { op: "hello"; proto: number }
  | { op: "batch"; seq: number; lseq: number; ops: EditOp[] };

export interface PipeSessionOpts {
  cwd?: string;
  /** 2 = opt into pipe protocol v2 via RIFTPIPE_PIPE_PROTO=2; default 1. */
  proto?: 1 | 2;
}

/** A live `--pipe` session on one text document. */
export class PipeSession {
  /** Host: share `file` and print a ticket peers join with. */
  static share(file: string, opts: PipeSessionOpts = {}): PipeSession {
    return new PipeSession(["pipe", "share", file, "--pipe", "--print-ticket"], opts);
  }

  /** Join a shared document via its ticket. */
  static join(ticket: string, file: string, opts: PipeSessionOpts = {}): PipeSession {
    return new PipeSession(["pipe", "join", ticket, file, "--pipe"], opts);
  }

  #proc: ReturnType<typeof spawnRiftpipe>;
  #remoteCbs: Array<(op: EditOp) => void> = [];
  #msgCbs: Array<(m: EditOp | CoreMsg) => void> = [];

  private constructor(args: string[], opts: PipeSessionOpts) {
    this.#proc = spawnRiftpipe(args, {
      cwd: opts.cwd,
      // Always set: an inherited RIFTPIPE_PIPE_PROTO=2 must not flip a v1 client.
      env: { RIFTPIPE_PIPE_PROTO: opts.proto === 2 ? "2" : "1" },
    });
    this.#proc.stdoutLines((line) => {
      let msg: EditOp | CoreMsg;
      try {
        msg = JSON.parse(line) as EditOp | CoreMsg;
      } catch {
        return; // non-protocol stdout noise
      }
      for (const cb of this.#msgCbs) cb(msg);
      if (msg.op === "snapshot" || msg.op === "insert" || msg.op === "delete") {
        for (const cb of this.#remoteCbs) cb(msg);
      }
    });
  }

  /** The share ticket (host side; a joiner's promise never resolves). */
  ticket(): Promise<string> {
    return this.#proc.ticket;
  }

  /** Send a local edit to the daemon. */
  send(op: LocalOp): void {
    this.#proc.child.stdin!.write(JSON.stringify(op) + "\n");
  }

  /** Subscribe to remote edits (what the other peers changed). */
  onRemote(cb: (op: EditOp) => void): void {
    this.#remoteCbs.push(cb);
  }

  /** Subscribe to every protocol line incl. v2 hello/batch. */
  onMessage(cb: (m: EditOp | CoreMsg) => void): void {
    this.#msgCbs.push(cb);
  }

  /** End the session: close stdin (the daemon exits cleanly) and wait. */
  async close(): Promise<void> {
    this.#proc.child.stdin!.end();
    await this.#proc.close();
  }
}

/** Apply one wire op to a string — the reference client-side interpretation. */
export function applyEditOp(text: string, op: EditOp): string {
  switch (op.op) {
    case "snapshot":
      return op.text;
    case "insert": {
      const chars = [...text];
      return chars.slice(0, op.pos).join("") + op.text + chars.slice(op.pos).join("");
    }
    case "delete": {
      const chars = [...text];
      return chars.slice(0, op.pos).join("") + chars.slice(op.pos + op.len).join("");
    }
  }
}
