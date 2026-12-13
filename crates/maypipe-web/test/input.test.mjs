import assert from "node:assert/strict";
import { test } from "node:test";
import { drawFrame, start } from "./setup.mjs";

const LEFT = 0x110, RIGHT = 0x111;
const mouse = (x, y, buttons = 0) => ({ offsetX: x, offsetY: y, buttons });

test("no press or release is lost with two mouse buttons down", () => {
  const { program, canvas } = start();
  const pointer = program.device("wl_pointer");
  program.window(400, 200);
  const at = (buttons) => mouse(500, 400, buttons);
  canvas.fire("pointermove", at(0));
  canvas.fire("pointerdown", at(1));
  canvas.fire("pointermove", at(3));
  canvas.fire("pointermove", at(2));
  canvas.fire("pointerup", at(0));
  const buttons = program.received(pointer, "button").map(([, , code, down]) => [code, down]);
  assert.deepEqual(buttons, [[LEFT, 1], [RIGHT, 1], [LEFT, 0], [RIGHT, 0]]);
});

test("the pointer moves to the window underneath when windows open or close", () => {
  const { program, canvas, input } = start();
  const below = program.window(600, 600);
  canvas.fire("pointermove", mouse(500, 400));
  assert.equal(input.focus, below.surface);
  const above = program.window(200, 200);
  drawFrame();
  assert.equal(input.focus, above.surface);
  program.request(above.surface, "destroy");
  drawFrame();
  assert.equal(input.focus, below.surface);
});

test("without a declared geometry, resizing starts from the actual size", () => {
  const { program, canvas } = start();
  const window = program.window(400, 200);
  canvas.fire("pointermove", mouse(500, 400));
  canvas.fire("pointerdown", mouse(500, 400, 1));
  program.request(window.toplevel, "resize", program.seat, 1, 8);
  canvas.fire("pointermove", mouse(510, 400, 1));
  assert.deepEqual(program.received(window.toplevel, "configure").at(-1).slice(0, 2), [410, 200]);
  canvas.fire("pointerup", mouse(510, 400));
  canvas.fire("pointermove", mouse(520, 400));
  assert.deepEqual(program.received(window.toplevel, "configure").at(-1).slice(0, 2), [410, 200]);
});

/** Opens a window and returns key functions and the keyboard events the program received. */
function typing(options) {
  const context = start(options);
  const keyboard = context.program.device("wl_keyboard");
  context.program.window(400, 200);
  const log = () =>
    context.program.events
      .filter(([object, name]) => object === keyboard && ["key", "modifiers"].includes(name))
      .map(([, name, ...args]) => (name === "key" ? args.slice(2) : ["modifiers", args[1], args[3]]));
  const press = (name, code, extra = {}) =>
    context.page.fire(name, { code, key: code.startsWith("Meta") ? "Meta" : code, ...extra });
  return { ...context, log, press };
}

test("Caps Lock applies before the first letter, and the keypad always types digits", () => {
  const { log, press } = typing();
  const before = log();
  assert.deepEqual(before.at(-1), ["modifiers", 0, 16]);
  press("keydown", "KeyA", { getModifierState: (name) => name === "CapsLock" });
  assert.deepEqual(log().slice(before.length), [["modifiers", 0, 18], [30, 1]]);
});

test("modifiers send the key before the state, letters the other way round", () => {
  const { log, press } = typing();
  const before = log().length;
  press("keydown", "ShiftLeft", { shiftKey: true });
  press("keydown", "KeyA", { shiftKey: true });
  press("keyup", "ShiftLeft");
  assert.deepEqual(log().slice(before), [[42, 1], ["modifiers", 1, 16], [30, 1], [42, 0], ["modifiers", 0, 16]]);
});

test("pressing Cmd releases a held letter", () => {
  const { log, press } = typing();
  press("keydown", "KeyJ");
  press("keydown", "MetaLeft", { metaKey: true });
  assert.deepEqual(log().at(-1), [36, 0]);
});

test("Cmd+V becomes Ctrl+V once the browser provides the content, and a lone Alt opens no menu", () => {
  const { log, press, input } = typing({ desktop: true });
  const keys = () => log().filter(([name]) => name !== "modifiers");
  press("keydown", "MetaLeft", { metaKey: true });
  press("keydown", "Period", { key: "v", metaKey: true });
  assert.deepEqual(keys(), [[56, 1], [29, 1], [56, 0], [29, 0]]);
  input.paste("Period");
  press("keyup", "MetaLeft");
  assert.deepEqual(keys().slice(4), [[29, 1], [52, 1], [52, 0], [29, 0]]);
  assert.deepEqual(log().at(-1), ["modifiers", 0, 16]);

  press("keydown", "Period", { key: "V", metaKey: true, shiftKey: true });
  input.paste("Period");
  assert.deepEqual(keys().slice(10), [[29, 1], [42, 1], [52, 1], [52, 0], [29, 0], [42, 0]]);
});

test("in desktop mode Cmd acts as Alt and its combinations are released at once", () => {
  const { log, press } = typing({ desktop: true });
  const before = log().length;
  press("keydown", "MetaLeft", { metaKey: true });
  press("keydown", "KeyJ", { metaKey: true });
  press("keyup", "MetaLeft");
  const expected = [[56, 1], ["modifiers", 8, 16], [36, 1], [36, 0], [56, 0], ["modifiers", 0, 16]];
  assert.deepEqual(log().slice(before), expected);
});
