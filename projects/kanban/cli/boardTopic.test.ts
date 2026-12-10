import assert from "node:assert/strict";
import { boardTopic } from "./boardTopic.ts";

const T1 = "0123456789abcdef".repeat(4);

Deno.test("boardTopic — the one 64-hex dir under .riftpipe-sync; null when none, several, or unreadable", async () => {
  const dir = await Deno.makeTempDir();
  try {
    assert.equal(await boardTopic(dir), null);
    assert.equal(await boardTopic(`${dir}/nope`), null);
    await Deno.mkdir(`${dir}/.riftpipe-sync/${T1}`, { recursive: true });
    await Deno.writeTextFile(`${dir}/.riftpipe-sync/x.rec`, "r"); // link-sync records sit directly inside: ignored
    await Deno.writeTextFile(`${dir}/.riftpipe-sync/${"d".repeat(64)}`, ""); // a file, not a dir: ignored
    await Deno.mkdir(`${dir}/.riftpipe-sync/abc`); // not a topic: ignored
    assert.equal(await boardTopic(dir), T1);
    assert.equal(await boardTopic(`${dir}/`), T1);
    await Deno.mkdir(`${dir}/.riftpipe-sync/${"e".repeat(64)}`);
    assert.equal(await boardTopic(dir), null);
  } finally {
    await Deno.remove(dir, { recursive: true });
  }
});
