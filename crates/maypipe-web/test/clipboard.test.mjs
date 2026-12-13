import assert from "node:assert/strict";
import { test } from "node:test";
import { start } from "./setup.mjs";

const { Clipboard } = await import("../static/clipboard.ts");
const TEXT = "text/plain;charset=utf-8";
const settle = () => new Promise((done) => setTimeout(done, 80));
const decode = ({ bytes }) => new TextDecoder().decode(bytes);

/** A fake computer clipboard. */
async function sync({ state = "granted", text = "start" } = {}) {
  const mac = { text, state, asked: 0, refuse: false };
  globalThis.ClipboardItem = class {
    constructor(content) {
      this.content = content;
    }
  };
  navigator.permissions = { query: async () => ({ state: mac.state }) };
  navigator.clipboard = {
    async read() {
      if (mac.state === "prompt") mac.asked++;
      if (!mac.text) return [];
      return [{ types: ["text/plain"], getType: async () => new Blob([mac.text]) }];
    },
    async write([item]) {
      if (mac.refuse) throw new DOMException("no user action", "NotAllowedError");
      mac.text = await (await item.content["text/plain"]).text();
    },
  };
  const listeners = {};
  const { selection } = start();
  globalThis.document.hasFocus = () => true;
  const original = globalThis.addEventListener;
  globalThis.addEventListener = (name, listener) => (listeners[name] = listener);
  const clipboard = new Clipboard(selection);
  globalThis.addEventListener = original;
  await settle();
  const fire = async (name, event) => {
    listeners[name](event);
    await settle();
  };
  const copy = async (value) => {
    const content = { mime: TEXT, bytes: new TextEncoder().encode(value) };
    selection.replace(null, [content]);
    selection.onCopy(content);
    await settle();
  };
  return { mac, selection, clipboard, fire, copy };
}

test("returning to the page offers the computer's content only if it changed", async () => {
  const { mac, selection, fire } = await sync();
  assert.deepEqual(selection.contents.map(decode), ["start"]);
  const { version } = selection;
  await fire("focus");
  assert.equal(selection.version, version);
  mac.text = "new";
  await fire("focus");
  assert.deepEqual(selection.contents.map(decode), ["new"]);
});

test("remote copies reach the computer and are not sent back on return", async () => {
  const { mac, selection, fire, copy } = await sync();
  await copy("remote");
  assert.equal(mac.text, "remote");
  const { version } = selection;
  await fire("focus");
  assert.equal(selection.version, version);
});

test("without permission, reading waits for the first interaction and asks only once", async () => {
  const { mac, fire } = await sync({ state: "prompt" });
  await fire("focus");
  assert.equal(mac.asked, 0);
  await fire("pointerdown");
  await fire("pointerdown");
  assert.equal(mac.asked, 1);
});

test("a refused write is retried on the next interaction, unless the page was left", async () => {
  const { mac, fire, copy } = await sync();
  mac.refuse = true;
  await copy("one");
  mac.refuse = false;
  await fire("keydown");
  assert.equal(mac.text, "one");
  mac.refuse = true;
  await copy("two");
  mac.refuse = false;
  mac.text = "newly copied on the computer";
  await fire("blur");
  await fire("keydown");
  assert.equal(mac.text, "newly copied on the computer");
});

test("the first interaction writes the remote copy before reading, so old content does not replace it", async () => {
  const { mac, selection, fire, copy } = await sync({ state: "prompt", text: "old" });
  mac.refuse = true;
  await copy("remote");
  mac.refuse = false;
  await fire("pointerdown");
  assert.equal(mac.text, "remote");
  assert.deepEqual(selection.contents.map(decode), ["remote"]);
});

test("clearing the computer's clipboard also removes its content from the remote side", async () => {
  const { mac, selection, fire } = await sync({ text: "password" });
  mac.text = "";
  await fire("focus");
  assert.deepEqual(selection.contents, []);
});

test("Cmd+V needs no permission and leaves identical remote content alone", async () => {
  const { selection, clipboard, fire } = await sync({ state: "denied" });
  let pastes = 0;
  clipboard.onPaste = () => pastes++;
  const paste = (text) => fire("paste", { preventDefault() {}, clipboardData: { getData: () => text, files: [] } });
  await paste("new");
  assert.deepEqual(selection.contents.map(decode), ["new"]);
  assert.equal(pastes, 0); // let the new content arrive first
  await new Promise((done) => setTimeout(done, 100));
  assert.equal(pastes, 1);
  const { version } = selection;
  await paste("new");
  await paste("");
  assert.equal(selection.version, version);
  assert.equal(pastes, 2);
});
