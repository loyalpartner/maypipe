import assert from "node:assert/strict";
import { test } from "node:test";
import { start } from "./setup.mjs";

const TEXT = "text/plain;charset=utf-8";
const bytes = (text) => new TextEncoder().encode(text);

/** Two programs; the one opened last has focus. */
function programs() {
  const context = start();
  const [first, second] = [context.program, new context.program.constructor(context.compositor)].map((program) => {
    const manager = program.add("wl_data_device_manager", 3);
    program.window(400, 200);
    const device = program.create("wl_data_device", manager, "get_data_device", program.seat);
    /** The latest content that can be pasted: `null` if none, `undefined` if never announced */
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

test("one program copies, another pastes, and the first provides the content", () => {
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

test("copied text reaches the browser and can be pasted after the program exits", () => {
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

test("content fetched from a program that disconnects right after copying can be pasted", () => {
  const { first, second, compositor } = programs();
  const source = first.copy(["text/html", TEXT]);
  const [, answer] = first.program.received(source, "send")[0];
  compositor.removeClient(first.program.client);
  answer(bytes("kept"));
  assert.equal(second.offer().mimes.includes("text/html"), false);
  assert.equal(second.paste(TEXT).received, "kept");
});

test("content that arrives after something else was copied is dropped", () => {
  const { first, selection } = programs();
  const copies = [];
  selection.onCopy = ({ bytes }) => copies.push(new TextDecoder().decode(bytes));
  const [slow, fast] = [first.copy([TEXT]), first.copy([TEXT])].map((source) => first.program.received(source, "send")[0][1]);
  fast(bytes("new"));
  slow(bytes("old"));
  assert.deepEqual(copies, ["new"]);
});

test("content from the browser replaces a copy and can be pasted after switching windows", () => {
  const { first, second, selection, compositor } = programs();
  const source = first.copy([TEXT]);
  selection.replace(null, [{ mime: TEXT, bytes: bytes("from the Mac") }]);
  assert.equal(first.program.received(source, "cancelled").length, 1);
  assert.equal(second.paste("UTF8_STRING").received, "from the Mac");
  assert.equal(second.paste("image/png").received, "");
  compositor.activate(compositor.windows[0]);
  assert.equal(first.paste(TEXT).received, "from the Mac");
});

test("after the copying program disconnects, only formats still available are offered", () => {
  const { first, second, compositor } = programs();
  const source = first.copy(["text/html", TEXT]);
  first.program.received(source, "send")[0][1](bytes("kept"));
  compositor.removeClient(first.program.client);
  assert.equal(second.offer().mimes.includes("text/html"), false);
  assert.equal(second.paste(TEXT).received, "kept");
});

test("clearing the clipboard stops pasting, but only for the program that owns it", () => {
  const { first, second } = programs();
  const source = first.copy([TEXT]);
  first.program.received(source, "send")[0][1](bytes("password"));
  second.program.request(second.device, "set_selection", null);
  assert.ok(second.offer());
  first.program.request(first.device, "set_selection", null);
  assert.equal(second.offer(), null);
});

test("copies not made by the user neither reach the computer nor replace its content", () => {
  const { first, second, selection } = programs();
  const copies = [];
  selection.onCopy = (content) => copies.push(content);
  first.program.received(first.copy([TEXT], 0), "send")[0][1](bytes("earlier"));
  assert.deepEqual(copies, []);

  selection.replace(null, [{ mime: TEXT, bytes: bytes("from the Mac") }]);
  const stale = first.copy([TEXT], 0);
  assert.equal(first.program.received(stale, "cancelled").length, 1);
  assert.equal(second.paste(TEXT).received, "from the Mac");
});
