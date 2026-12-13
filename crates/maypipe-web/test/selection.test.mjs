import assert from "node:assert/strict";
import { test } from "node:test";
import { start } from "./setup.mjs";

const TEXT = "text/plain;charset=utf-8";
const bytes = (text) => new TextEncoder().encode(text);

/** 两个程序，后打开的有焦点。 */
function programs() {
  const context = start();
  const [first, second] = [context.program, new context.program.constructor(context.compositor)].map((program) => {
    const manager = program.add("wl_data_device_manager", 3);
    program.window(400, 200);
    const device = program.create("wl_data_device", manager, "get_data_device", program.seat);
    /** 最近一次能粘贴的内容；没有就是 `null`，没通知过是 `undefined` */
    const offer = () => {
      const sent = program.received(device, "selection").at(-1)?.[0];
      return sent && Object.assign(sent, { mimes: program.offers.get(sent) });
    };
    const paste = (mime) => {
      const file = {};
      program.request(offer(), "receive", mime, file);
      return file;
    };
    const copy = (mimes, serial = 1) => {
      const source = program.copied(mimes);
      program.request(device, "set_selection", source, serial);
      return source;
    };
    return { program, device, offer, paste, copy };
  });
  return { ...context, first, second };
}

test("一个程序复制，另一个程序粘贴，内容由前一个程序给出", () => {
  const { first, second } = programs();
  const source = first.copy(["text/html", TEXT]);
  assert.deepEqual(second.offer().mimes, ["text/html", TEXT]);
  assert.equal(first.offer(), undefined);
  const file = second.paste("text/html");
  const [mime, answer] = first.program.received(source, "send").at(-1);
  assert.equal(mime, "text/html");
  answer(bytes("<b>"));
  assert.equal(file.received, "<b>");
});

test("复制后取回文本给浏览器，程序退出后仍能粘贴", () => {
  const { first, second, selection } = programs();
  const copies = [];
  selection.onCopy = ({ mime, bytes }) => copies.push([mime, new TextDecoder().decode(bytes)]);
  const source = first.copy(["image/png", "UTF8_STRING"]);
  const [mime, answer] = first.program.received(source, "send")[0];
  assert.equal(mime, "UTF8_STRING");
  answer(bytes("你好"));
  assert.deepEqual(copies, [[TEXT, "你好"]]);
  first.program.request(source, "destroy");
  assert.equal(second.paste("text/plain").received, "你好");
});

test("程序复制后马上断开，取回的内容照样能粘贴", () => {
  const { first, second, compositor } = programs();
  const source = first.copy(["text/html", TEXT]);
  const [, answer] = first.program.received(source, "send")[0];
  compositor.removeClient(first.program.client);
  answer(bytes("留下"));
  assert.equal(second.offer().mimes.includes("text/html"), false);
  assert.equal(second.paste(TEXT).received, "留下");
});

test("取回得太慢，已经复制了别的，就不要了", () => {
  const { first, selection } = programs();
  const copies = [];
  selection.onCopy = ({ bytes }) => copies.push(new TextDecoder().decode(bytes));
  const [slow, fast] = [first.copy([TEXT]), first.copy([TEXT])].map((source) => first.program.received(source, "send")[0][1]);
  fast(bytes("新"));
  slow(bytes("旧"));
  assert.deepEqual(copies, ["新"]);
});

test("浏览器给的内容换掉程序复制的，切换窗口后也能粘贴", () => {
  const { first, second, selection, compositor } = programs();
  const source = first.copy([TEXT]);
  selection.replace(null, [{ mime: TEXT, bytes: bytes("来自 Mac") }]);
  assert.equal(first.program.received(source, "cancelled").length, 1);
  assert.equal(second.paste("UTF8_STRING").received, "来自 Mac");
  assert.equal(second.paste("image/png").received, "");
  compositor.activate(compositor.windows[0]);
  assert.equal(first.paste(TEXT).received, "来自 Mac");
});

test("复制的程序断开后，别的程序只看到还能给出的格式", () => {
  const { first, second, compositor } = programs();
  const source = first.copy(["text/html", TEXT]);
  first.program.received(source, "send")[0][1](bytes("留下"));
  compositor.removeClient(first.program.client);
  assert.equal(second.offer().mimes.includes("text/html"), false);
  assert.equal(second.paste(TEXT).received, "留下");
});

test("程序主动清空剪贴板后，别的程序不能再粘贴；清空别人的不算", () => {
  const { first, second } = programs();
  const source = first.copy([TEXT]);
  first.program.received(source, "send")[0][1](bytes("密码"));
  second.program.request(second.device, "set_selection", null);
  assert.ok(second.offer());
  first.program.request(first.device, "set_selection", null);
  assert.equal(second.offer(), null);
});

test("不是用户复制的内容不写进电脑，也不换掉从电脑来的", () => {
  const { first, second, selection } = programs();
  const copies = [];
  selection.onCopy = (content) => copies.push(content);
  first.program.received(first.copy([TEXT], 0), "send")[0][1](bytes("以前的"));
  assert.deepEqual(copies, []);

  selection.replace(null, [{ mime: TEXT, bytes: bytes("来自 Mac") }]);
  const stale = first.copy([TEXT], 0);
  assert.equal(first.program.received(stale, "cancelled").length, 1);
  assert.equal(second.paste(TEXT).received, "来自 Mac");
});
