import assert from "node:assert/strict";
import { parseVote, tallyVotes, votePayload, votesPath } from "./votes.ts";

const e = (payload: string, seq = 0) => ({ writer: "w", seq, payload });
// The tally is a prototype-less object; compare its entries as a plain one.
const tally = (xs: { payload: string }[]) => ({ ...tallyVotes(xs) });

Deno.test("tallyVotes — counts duplicates per card", () => {
  assert.deepEqual(tally([e('{"card":"a"}'), e('{"card":"a"}'), e('{"card":"b"}')]), { a: 2, b: 1 });
});

Deno.test("tallyVotes — malformed payloads, {} and an empty card are ignored", () => {
  assert.deepEqual(tally([e("not json"), e("{}"), e('{"card":""}'), e('{"card":7}'), e("null"), e('{"card":"x"}')]), { x: 1 });
  assert.equal(parseVote("{"), null);
});

Deno.test("tallyVotes — offline (seq -1) entries count", () => {
  assert.deepEqual(tally([e('{"card":"a"}'), { writer: "", seq: -1, payload: '{"card":"a"}' }]), { a: 2 });
});

Deno.test("tallyVotes — order doesn't matter", () => {
  const xs = [e('{"card":"a"}'), e('{"card":"b"}'), e('{"card":"a"}'), e("junk")];
  assert.deepEqual(tally(xs), tally([...xs].reverse()));
});

Deno.test("votePayload — round-trips through parseVote", () => {
  assert.equal(parseVote(votePayload("tk_1")), "tk_1");
});

Deno.test("votesPath — project's vote log", () => {
  assert.equal(votesPath("a"), "a/votes.wal");
});

Deno.test("tallyVotes — card ids that name Object.prototype members count like any other", () => {
  const t = tallyVotes([e('{"card":"__proto__"}'), e('{"card":"__proto__"}'), e('{"card":"constructor"}'), e('{"card":"toString"}')]);
  assert.equal(t["__proto__"], 2);
  assert.equal(t["constructor"], 1);
  assert.equal(t["toString"], 1);
  assert.deepEqual(Object.keys(t).sort(), ["__proto__", "constructor", "toString"]);
});
