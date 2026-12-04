import assert from "node:assert/strict";
import { boardListPath, parseBoardList } from "./boardList.ts";

Deno.test("parseBoardList — parses [[board]] entries, comments, booleans/ints, and skips other tables", () => {
  const toml = `# riftpipe board list
version = 1

[other]
slug = "ignored"
dir = "/ignored"

[[board]] # first
slug = "alpha"
dir = "/home/u/boards/alpha"
role = "host"
access = "restricted"
restricted = false
count = 3
name = "Alpha \\"One\\" # not a comment" # trailing comment

[[board]]
slug = "beta"
dir = "/tmp/beta"
role = "join"
restricted = true

[[other_array]]
slug = "ignored2"
dir = "/ignored2"

[[board]]
slug = 123
dir = "/missing-string-slug"

[[board]]
slug = "no-dir"
`;
  assert.deepEqual(parseBoardList(toml), [
    { slug: "alpha", dir: "/home/u/boards/alpha", role: "host", name: 'Alpha "One" # not a comment' },
    { slug: "beta", dir: "/tmp/beta", role: "join", name: null },
  ]);
});

Deno.test("boardListPath — respects RIFTPIPE_CONFIG_DIR, XDG_CONFIG_HOME, and HOME", () => {
  assert.equal(
    boardListPath({ RIFTPIPE_CONFIG_DIR: "/custom/cfg", XDG_CONFIG_HOME: "/xdg", HOME: "/home/u" }),
    "/custom/cfg/boards.toml",
  );
  assert.equal(
    boardListPath({ XDG_CONFIG_HOME: "/xdg", HOME: "/home/u" }),
    "/xdg/riftpipe/boards.toml",
  );
  assert.equal(
    boardListPath({ HOME: "/home/u" }),
    "/home/u/.config/riftpipe/boards.toml",
  );
});
