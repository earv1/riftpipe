import assert from "node:assert/strict";
import { parseVote, tallyVotes, votePayload } from "./votes.ts";

const e = (payload: string, seq = 0) => ({ writer: "w", seq, payload });

Deno.test("tallyVotes — counts duplicates per card", () => {
  assert.deepEqual(tallyVotes([e('{"card":"a"}'), e('{"card":"a"}'), e('{"card":"b"}')]), { a: 2, b: 1 });
});

Deno.test("tallyVotes — malformed payloads, {} and an empty card are ignored", () => {
  assert.deepEqual(tallyVotes([e("not json"), e("{}"), e('{"card":""}'), e('{"card":7}'), e("null"), e('{"card":"x"}')]), { x: 1 });
  assert.equal(parseVote("{"), null);
});

Deno.test("tallyVotes — offline (seq -1) entries count", () => {
  assert.deepEqual(tallyVotes([e('{"card":"a"}'), { writer: "", seq: -1, payload: '{"card":"a"}' }]), { a: 2 });
});

Deno.test("tallyVotes — order doesn't matter", () => {
  const xs = [e('{"card":"a"}'), e('{"card":"b"}'), e('{"card":"a"}'), e("junk")];
  assert.deepEqual(tallyVotes(xs), tallyVotes([...xs].reverse()));
});

Deno.test("votePayload — round-trips through parseVote", () => {
  assert.equal(parseVote(votePayload("tk_1")), "tk_1");
});
