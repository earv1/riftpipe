// Shared leak checks for the card-link smoke specs. Never print a captured URL or clipboard value.
const HISTORY_KEY = "__cardLinkHistory";

export function recordCardLinkHistory(context) {
  return context.addInitScript((key) => {
    for (const method of ["pushState", "replaceState"]) {
      const original = history[method].bind(history);
      history[method] = (...args) => {
        original(...args);
        const writes = JSON.parse(sessionStorage.getItem(key) ?? "[]");
        writes.push(location.href);
        sessionStorage.setItem(key, JSON.stringify(writes));
      };
    }
  }, HISTORY_KEY);
}

/** Capture startup logs too, before the test has read the fixture's credentials. Never echo a log. */
export function recordCardLinkConsole(context) {
  const messages = [];
  context.on("console", (message) => messages.push(message.text()));
  return (boards) => {
    for (const message of messages) assertNoBoardLinkSecrets(message, "the browser console", boards);
  };
}

/** Read the fixture's full topic from OPFS, not from the URL or the clipboard under test. */
export async function cardLinkSecrets(page) {
  const { ticket, topics } = await page.evaluate(async () => {
    const ticket = globalThis.riftpipe.boardLink();
    const fp = globalThis.riftpipe.boardFingerprint();
    const root = await navigator.storage.getDirectory();
    const boards = await root.getDirectoryHandle(".boards");
    const topics = [];
    for await (const [name, handle] of boards.entries()) {
      if (handle.kind === "directory" && fp && name.startsWith(fp) && /^[0-9a-f]{64}$/.test(name)) topics.push(name);
    }
    return { ticket, topics };
  });
  if (!/^[0-9a-f]{130,}$/.test(ticket ?? "") || topics.length !== 1) throw new Error("could not read the fixture ticket and full topic");
  return { ticket, topic: topics[0], secret: ticket.slice(0, 64) }; // The first 32 ticket bytes are the board secret.
}

export function assertNoBoardLinkSecrets(value, surface, boards) {
  const text = value.replace(/%([0-9a-f]{2})/gi, (_, byte) => String.fromCharCode(parseInt(byte, 16))).toLowerCase();
  for (const { ticket, topic, secret } of boards) {
    if (ticket && text.includes(ticket)) throw new Error(`${surface} contains a board ticket (redacted)`);
    if (topic && text.includes(topic)) throw new Error(`${surface} contains a full board topic (redacted)`);
    if (secret && text.includes(secret)) throw new Error(`${surface} contains a board secret (redacted)`);
  }
}

export async function assertCleanCardLinkHistory(page, boards) {
  const writes = await page.evaluate((key) => JSON.parse(sessionStorage.getItem(key) ?? "[]"), HISTORY_KEY);
  for (const url of writes) assertNoBoardLinkSecrets(url, "a history write", boards);
}

export async function assertCleanCardLinkUrl(page, boards) {
  const url = page.url();
  assertNoBoardLinkSecrets(url, "the address bar", boards);
  if (new URL(url).hash) throw new Error("the address bar kept a fragment (redacted)");
  await assertCleanCardLinkHistory(page, boards);
}

/** Playwright itself may include an invite URL in a navigation failure. */
export function redactCardLinkError(error) {
  const message = error instanceof Error ? error.message : String(error);
  return message.replace(/(?:[0-9a-f]|%(?:3[0-9]|[46][1-6])){64,}/gi, "<redacted>");
}
