# riftpipe (npm)

Typed TypeScript glue over the `riftpipe` CLI — build on riftpipe's P2P CRDT
sync without touching Rust. The package spawns the prebuilt binary and types
its language-agnostic seams:

| Seam | CLI | API |
|---|---|---|
| Editor edit-stream (JSON lines on stdio) | `pipe share/join --pipe` | `PipeSession` |
| Tree sync breadcrumbs (`SYNCED:` / `DELETED:` lines) | `connect` / `connect --accept` | `TreeSession` |
| Auth (restricted boards) | `requests`/`approve`/`members`/`grant`/`revoke` | `requests`/`approve`/`members`/`grant`/`revoke`, `TreeSession.onAccessRequest`/`onReadKey` |
| Static hosting + SSE change events | `serve` | `Serve` |

## Binary resolution

`riftpipeBinary()` picks, in order: `$RIFTPIPE_BIN` → a packaged `bin/riftpipe`
(how a published release ships it) → `target/{release,debug}/riftpipe` in an
enclosing cargo checkout (the dev loop) → `riftpipe` on `$PATH`.

## Example

```ts
import { PipeSession, TreeSession, Serve, requests, approve, members } from "riftpipe";

// Live text sync between two processes, zero servers:
const host = PipeSession.share("notes.md");
const ticket = await host.ticket();
const peer = PipeSession.join(ticket, "notes.md");
peer.onRemote((op) => console.log("remote edit", op));
host.send({ op: "insert", pos: 0, text: "hello " });

// Host a folder on the gossip mesh (browsers join the same ticket):
const mesh = TreeSession.host("shared/");
console.log("join with:", await mesh.ticket());
mesh.onSynced((path) => console.log("peer wrote", path));
mesh.onDeleted((path) => console.log("peer deleted", path));

// Restricted board: approve a keyless joiner by its safety code.
const board = TreeSession.host("board/", { restricted: true });
board.onAccessRequest((r) => console.log("asking:", r.name, r.safety));
// … out-of-band, once r.safety matches what the joiner shows:
await approve("board/", "a1b2 c3d4");
console.log(await requests("board/"), await members("board/"));

// Live-updating static site over a synced dir:
const site = await Serve.start("shared/", { port: 8080 });
for await (const ev of site.events()) console.log("changed:", ev.path);
```

### Protocol v2

`PipeSession.share(file, { proto: 2 })` (or `join`) spawns the daemon with
`RIFTPIPE_PIPE_PROTO=2`. Its first line is `{"op":"hello","proto":2}`, and each
remote change arrives as one atomic `{"op":"batch","seq":S,"lseq":L,"ops":[…]}`
— subscribe with `onMessage` (`onRemote` only sees v1 op lines). Local edits
carry `"ack":K`. The client rule: apply a batch only if `lseq` equals the number
of messages you have sent (otherwise drop it — the daemon sends a corrected
one); stamp each edit with the last applied `seq` as `ack`. Without
`proto: 2` the daemon is spawned with `RIFTPIPE_PIPE_PROTO=1`, so an inherited
`=2` can't switch a v1 client.

## Rows (DB rows as documents)

A table is a directory and a row is `<table>/<id>/row.toml` — flat
`key = value` lines that riftpipe merges **per field**: concurrent edits to
different fields of one row both survive (DESIGN.md §17.8). A text field that
needs a character-level merge is a sibling `<table>/<id>/<field>.md`.

```ts
import { Table, type FileApi } from "riftpipe/rows";

// Any file API over the synced tree: the browser's wasm exports, or Node fs.
const fs: FileApi = { read, write, remove, list, isDeleted };
const contacts = new Table(fs, {
  name: "contacts",
  fields: { name: "string", age: "int", vip: "bool" },
  text: ["notes"],          // contacts/<id>/notes.md
  index: ["vip"],           // in-memory equality index for query()
});

await contacts.put("c1", { name: "Ada", age: 36, vip: true });
await contacts.patch("c1", { age: 37 });       // one read, one write; other fields kept
await contacts.writeText("c1", "notes", "Met at the conference.\n");
const vips = await contacts.query({ where: { vip: true }, sort: "age", desc: true });
watch((path) => contacts.refresh(path));      // keep the query cache coherent
await contacts.delete("c1");                  // notes.md first, row.toml last
```

`riftpipe/rows` has zero imports and no DOM or Node APIs, so browser apps
import it (or the source file, `src/rows.ts`) — never the root `riftpipe`
entry, which pulls in Node modules. The same rows read natively with
`riftpipe query <dir> <table> [--where f=v] [--sort f] [--desc] [--limit n]`.

## Develop

```sh
npm install
npm run build       # tsc → dist/
cargo build         # in the repo root, so the wrapper finds the dev binary
npm test            # spawns the real binary: pipe round-trip, serve+SSE, mesh
```
