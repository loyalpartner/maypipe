import assert from "node:assert/strict";
import { test } from "node:test";
import { drawFrame, start } from "./setup.mjs";

/** 打开一个有输入框的窗口，光标在窗口的 (10, 20)。 */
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
  /** 输入法显示拼写内容 */
  const compose = (value) => {
    if (!context.ime.composing) box.fire("compositionstart");
    Object.assign(box, { value, selectionStart: value.length, selectionEnd: value.length });
    box.fire("input");
  };
  const text = () =>
    program.events
      .filter(([object, name]) => object === input && ["preedit_string", "commit_string", "done"].includes(name))
      .map(([, name, ...args]) => [name, ...args]);
  const keys = () => program.received(keyboard, "key").map(([, , code, down]) => [code, down]);
  return { ...context, window, textInput: input, commit, key, ime, compose, text, keys };
}

test("输入框跟着程序的光标，失去焦点后按键不经过输入法", () => {
  const { box, commit, window } = editing();
  assert.equal(document.activeElement, box);
  assert.deepEqual([box.style.left, box.style.top], [`${window.x + 10}px`, `${window.y + 20}px`]);
  commit(["disable"]);
  assert.equal(document.activeElement, null);
});

test("拼写时只发文字，不发按键", () => {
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

test("输入法原样放行的字符发按键，改过的发文字", () => {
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

test("描述没变或正在拼写时不应答", () => {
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

test("密码框不经过输入法", () => {
  editing({ purpose: 8 });
  assert.equal(document.activeElement, null);
});

test("按着 Option 时是快捷键，松开后恢复", () => {
  const { key, page, box, keys } = editing();
  key("AltLeft", "Alt", { altKey: true });
  assert.equal(document.activeElement, null);
  key("KeyE", "Dead", { altKey: true, keyCode: 229 });
  assert.deepEqual(keys(), [[56, 1], [18, 1]]);
  page.fire("keyup", { code: "AltLeft", key: "Alt" });
  assert.equal(document.activeElement, box);
});

test("点击时先留下没拼完的文字", () => {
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

test("没在拼写时，Ctrl 组合键总是发给程序", () => {
  const { key, compose, keys } = editing();
  key("ControlLeft", "Control", { ctrlKey: true });
  key("KeyC", "c", { ctrlKey: true, keyCode: 229 });
  assert.deepEqual(keys(), [[29, 1], [46, 1]]);
  compose("n");
  key("KeyV", "v", { ctrlKey: true, keyCode: 229 });
  assert.equal(keys().length, 2);
});
