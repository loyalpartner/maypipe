import assert from "node:assert/strict";
import { test } from "node:test";
import { start } from "./setup.mjs";

const { Clipboard } = await import("../static/clipboard.ts");
const TEXT = "text/plain;charset=utf-8";
const settle = () => new Promise((done) => setTimeout(done, 20));
const decode = ({ bytes }) => new TextDecoder().decode(bytes);

/** 模拟电脑的剪贴板。 */
async function sync({ state = "granted", text = "开始" } = {}) {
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
      return [{ types: ["text/plain"], getType: async () => new Blob([mac.text]) }];
    },
    async write([item]) {
      if (mac.refuse) throw new Error("没有用户操作");
      mac.text = await (await item.content["text/plain"]).text();
    },
  };
  const listeners = {};
  const { selection } = start();
  globalThis.document.hasFocus = () => true;
  const original = globalThis.addEventListener;
  globalThis.addEventListener = (name, listener) => (listeners[name] = listener);
  new Clipboard(selection);
  globalThis.addEventListener = original;
  await settle();
  const fire = async (name) => {
    listeners[name]();
    await settle();
  };
  const copy = async (value) => {
    selection.replace(null, []);
    selection.onCopy({ mime: TEXT, bytes: new TextEncoder().encode(value) });
    await settle();
  };
  return { mac, selection, fire, copy };
}

test("切回网页时，电脑上的内容变了才提供给远端", async () => {
  const { mac, selection, fire } = await sync();
  assert.deepEqual(selection.contents.map(decode), ["开始"]);
  const { version } = selection;
  await fire("focus");
  assert.equal(selection.version, version);
  mac.text = "新的";
  await fire("focus");
  assert.deepEqual(selection.contents.map(decode), ["新的"]);
});

test("远端复制的内容写进电脑，切回来时不会再送回去", async () => {
  const { mac, selection, fire, copy } = await sync();
  await copy("远端");
  assert.equal(mac.text, "远端");
  const { version } = selection;
  await fire("focus");
  assert.equal(selection.version, version);
});

test("没授权时不主动读，第一次操作网页时才询问一次", async () => {
  const { mac, fire } = await sync({ state: "prompt" });
  await fire("focus");
  assert.equal(mac.asked, 0);
  await fire("pointerdown");
  await fire("pointerdown");
  assert.equal(mac.asked, 1);
});

test("浏览器暂时不准写，就等用户操作时再写；离开过网页就算了", async () => {
  const { mac, fire, copy } = await sync();
  mac.refuse = true;
  await copy("一");
  mac.refuse = false;
  await fire("keydown");
  assert.equal(mac.text, "一");
  mac.refuse = true;
  await copy("二");
  mac.refuse = false;
  mac.text = "电脑上新复制的";
  await fire("blur");
  await fire("keydown");
  assert.equal(mac.text, "电脑上新复制的");
});
