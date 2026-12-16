import assert from "node:assert/strict";
import { test } from "node:test";
import { drawFrame, start } from "./setup.mjs";

/** Opens a window with a text field whose cursor is at (10, 20). */
function editing({ purpose = 0 } = {}) {
  const context = start();
  const { program, box, page } = context;
  const keyboard = program.device("wl_keyboard");
  const window = program.window(400, 200);
  const input = program.create("zwp_text_input_v3", program.add("zwp_text_input_manager_v3"), "get_text_input", program.seat);
  const commit = (...requests) => {
    for (const [name, ...args] of requests) program.request(input, name, ...args);
    program.request(input, "commit");
    drawFrame();
  };
  commit(["enable"], ["set_content_type", 0, purpose], ["set_cursor_rectangle", 10, 20, 1, 16]);
  const key = (code, key, extra = {}) => page.fire("keydown", { code, key, keyCode: 0, ...extra });
  const ime = { keyCode: 229 };
  /** The input method shows composed text */
  const compose = (value) => {
    if (!context.ime.composing) box.fire("compositionstart");
    Object.assign(box, { value, selectionStart: value.length, selectionEnd: value.length });
    box.fire("input", { isComposing: true, inputType: "insertCompositionText" });
  };
  const text = () =>
    program.events
      .filter(([object, name]) => object === input && ["preedit_string", "commit_string", "done"].includes(name))
      .map(([, name, ...args]) => [name, ...args]);
  const keys = () => program.received(keyboard, "key").map(([, , code, down]) => [code, down]);
  return { ...context, window, textInput: input, commit, key, ime, compose, text, keys };
}

test("the text field follows the cursor, and keys bypass the input method without focus", () => {
  const { box, commit, window } = editing();
  assert.equal(document.activeElement, box);
  assert.deepEqual([box.style.left, box.style.top], [`${window.x + 10}px`, `${window.y + 20}px`]);
  commit(["disable"]);
  assert.equal(document.activeElement, null);
});

test("composing sends text but no keys", () => {
  const { key, ime, compose, box, text, keys } = editing();
  const before = text().length;
  key("KeyN", "n", ime);
  compose("你n");
  key("Space", " ", ime);
  box.fire("compositionend", { data: "你好" });
  assert.deepEqual(text().slice(before), [["preedit_string", "你n", 4, 4], ["done", 1], ["commit_string", "你好"], ["done", 1]]);
  assert.deepEqual(keys(), []);
  assert.equal(box.value, "");
});

test("a candidate chosen on an iPhone is sent even without compositionend", () => {
  const { compose, box, text } = editing();
  const before = text().length;
  compose("ni");
  box.value = "nih"; // Safari does not mark it as composing
  box.fire("input", { isComposing: false, inputType: "insertCompositionText" });
  box.value = "你";
  box.fire("input", { isComposing: false, inputType: "insertText" });
  assert.deepEqual(text().slice(before).filter(([name]) => name === "commit_string"), [["commit_string", "你"]]);
  assert.equal(box.value, "");
});

test("text from a phone keyboard, which names no key, is sent as text", () => {
  const { key, ime, box, text, keys } = editing();
  const before = text().length;
  key("", "a", ime);
  box.value = "a";
  box.fire("input", { isComposing: false, inputType: "insertText" });
  assert.deepEqual(text().slice(before), [["commit_string", "a"], ["done", 1]]);
  assert.deepEqual(keys(), []);
});

test("a word an iPhone keyboard reports as one key is sent as text", () => {
  const { key, ime, box, text, keys } = editing();
  const before = text().length;
  key("Unidentified", "你好吗", ime);
  box.value = "你好吗";
  box.fire("input", { isComposing: false, inputType: "insertText" });
  assert.deepEqual(text().slice(before), [["commit_string", "你好吗"], ["done", 1]]);
  assert.deepEqual(keys(), []);
});

test("unchanged characters are sent as keys, changed ones as text", () => {
  const { key, ime, box, text, keys } = editing();
  const before = text().length;
  key("KeyA", "a", ime);
  box.value = "a";
  box.fire("input");
  assert.deepEqual(keys(), [[30, 1]]);
  assert.equal(text().length, before);
  key("Comma", ",", ime);
  box.value = "，";
  box.fire("input");
  assert.deepEqual(text().slice(before), [["commit_string", "，"], ["done", 1]]);
  assert.deepEqual(keys(), [[30, 1]]);
});

test("no answer while composing or when the description is unchanged", () => {
  const { commit, compose, text } = editing();
  const answers = () => text().filter(([name]) => name === "done").length;
  assert.equal(answers(), 1);
  commit(["set_cursor_rectangle", 10, 20, 1, 16]);
  assert.equal(answers(), 1);
  commit(["set_cursor_rectangle", 30, 20, 1, 16]);
  assert.equal(answers(), 2);
  compose("n");
  assert.equal(answers(), 3);
  commit(["set_cursor_rectangle", 50, 20, 1, 16]);
  assert.equal(answers(), 3);
});

test("password fields bypass the input method", () => {
  editing({ purpose: 8 });
  assert.equal(document.activeElement, null);
});

test("Option makes shortcuts until it is released", () => {
  const { key, page, box, keys } = editing();
  key("AltLeft", "Alt", { altKey: true });
  assert.equal(document.activeElement, null);
  key("KeyE", "Dead", { altKey: true, keyCode: 229 });
  assert.deepEqual(keys(), [[56, 1], [18, 1]]);
  page.fire("keyup", { code: "AltLeft", key: "Alt" });
  assert.equal(document.activeElement, box);
});

test("clicking keeps the unfinished text first", () => {
  const { program, canvas, compose, text } = editing();
  const pointer = program.device("wl_pointer");
  compose("ni");
  canvas.fire("pointermove", { offsetX: 500, offsetY: 400, buttons: 0 });
  canvas.fire("pointerdown", { offsetX: 500, offsetY: 400, buttons: 1 });
  assert.deepEqual(text().at(-2), ["commit_string", "ni"]);
  const order = program.events.map(([, name]) => name);
  assert.ok(order.lastIndexOf("commit_string") < order.lastIndexOf("button"));
  assert.equal(program.received(pointer, "button").length, 1);
});

test("when not composing, Ctrl combinations always reach the program", () => {
  const { key, compose, keys } = editing();
  key("ControlLeft", "Control", { ctrlKey: true });
  key("KeyC", "c", { ctrlKey: true, keyCode: 229 });
  assert.deepEqual(keys(), [[29, 1], [46, 1]]);
  compose("n");
  key("KeyV", "v", { ctrlKey: true, keyCode: 229 });
  assert.equal(keys().length, 2);
});

test("the cursor of a program with IBus is relative to the focused window, in pixels", async () => {
  const { RemoteIme } = await import("../static/ime.ts");
  let socket;
  globalThis.WebSocket = class {
    static OPEN = 1;
    readyState = 1;
    sent = [];
    constructor() {
      socket = this;
    }
    send(data) {
      this.sent.push(JSON.parse(data));
    }
  };
  const { compositor, textInputs, program } = start();
  program.device("wl_keyboard");
  const window = program.window(400, 200);
  const ime = new RemoteIme(compositor, "ime", "us", () => textInputs.focus);
  assert.equal(ime.cursor, null);
  textInputs.focus.scale = 2;
  const { x, y } = window;
  socket.onmessage({ data: '{"cursor":[20,40,2,32]}' });
  assert.deepEqual(ime.cursor, [x + 10, y + 20, 1, 16]);
  socket.onmessage({ data: '{"cursor":null}' });
  assert.deepEqual(ime.cursor, [x, y + 100, 0, 0]);
  ime.compose({ commit: "你好", preedit: "", cursor: [0, 0] });
  assert.deepEqual(socket.sent, [{ commit: "你好", preedit: "", cursor: [0, 0] }]);
  socket.onmessage({ data: "null" });
  assert.equal(ime.cursor, null);
});
