import assert from "node:assert/strict";
import { test } from "node:test";
import { start } from "./setup.mjs";

const { Clipboard } = await import("../static/clipboard.ts");
const TEXT = "text/plain;charset=utf-8";
const settle = () => new Promise((done) => setTimeout(done, 80));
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
      if (!mac.text) return [];
      return [{ types: ["text/plain"], getType: async () => new Blob([mac.text]) }];
    },
    async write([item]) {
      if (mac.refuse) throw new DOMException("没有用户操作", "NotAllowedError");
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

test("第一次操作时先写入远端复制的内容，再读，旧内容不会盖掉它", async () => {
  const { mac, selection, fire, copy } = await sync({ state: "prompt", text: "旧" });
  mac.refuse = true;
  await copy("远端");
  mac.refuse = false;
  await fire("pointerdown");
  assert.equal(mac.text, "远端");
  assert.deepEqual(selection.contents.map(decode), ["远端"]);
});

test("电脑上清空后，远端也不能再粘贴从电脑来的内容", async () => {
  const { mac, selection, fire } = await sync({ text: "密码" });
  mac.text = "";
  await fire("focus");
  assert.deepEqual(selection.contents, []);
});

test("按 Cmd+V 时不用授权；内容和远端的一样就不换", async () => {
  const { selection, clipboard, fire } = await sync({ state: "denied" });
  let pastes = 0;
  clipboard.onPaste = () => pastes++;
  const paste = (text) => fire("paste", { preventDefault() {}, clipboardData: { getData: () => text, files: [] } });
  await paste("新的");
  assert.deepEqual(selection.contents.map(decode), ["新的"]);
  assert.equal(pastes, 0); // 等新内容先到
  await new Promise((done) => setTimeout(done, 100));
  assert.equal(pastes, 1);
  const { version } = selection;
  await paste("新的");
  await paste("");
  assert.equal(selection.version, version);
  assert.equal(pastes, 2);
});
