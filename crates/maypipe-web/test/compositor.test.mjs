import assert from "node:assert/strict";
import { test } from "node:test";
import { drawFrame, start } from "./setup.mjs";

const size = (program, window) => program.received(window.toplevel, "configure").at(-1).slice(0, 2);

const REFRESH = 3;

test("a window that opens maximized is sized by the program and centered when restored", () => {
  const { program } = start();
  const window = program.window();
  program.request(window.toplevel, "set_maximized");
  program.request(window.surface, "commit");
  assert.deepEqual(size(program, window), [1000, 800]);
  program.draw(window.surface, 1000, 800);
  program.request(window.toplevel, "unset_maximized");
  assert.deepEqual(size(program, window), [0, 0]);

  program.draw(window.surface, 1000, 800); // not acknowledged yet, so it does not move
  assert.deepEqual([window.x, window.y], [0, 0]);
  program.request(window.xdg, "ack_configure", program.received(window.xdg, "configure").at(-1)[0]);
  program.draw(window.surface, 400, 200);
  assert.deepEqual([window.x, window.y], [300, 300]);
});

test("restoring a window that was never maximized changes nothing", () => {
  const { program, compositor } = start();
  const fresh = program.window();
  program.request(fresh.toplevel, "unset_fullscreen");
  program.request(fresh.surface, "commit");
  assert.deepEqual(size(program, fresh), [0, 0]);
  program.draw(fresh.surface, 400, 200);

  program.request(fresh.toplevel, "set_maximized");
  program.request(fresh.toplevel, "unset_maximized");
  assert.deepEqual([...size(program, fresh), fresh.x, fresh.y], [400, 200, 300, 300]);
  compositor.moveTo(fresh, 10, 20);
  program.request(fresh.toplevel, "unset_fullscreen");
  assert.deepEqual([fresh.x, fresh.y], [10, 20]);
});

test("in desktop mode the window fills the canvas", () => {
  const { program } = start({ desktop: true });
  const window = program.window();
  program.request(window.surface, "commit");
  assert.deepEqual(size(program, window), [1000, 800]);
});

test("on touch screens main windows fill the canvas, and their dialogs do not", () => {
  const { program } = start({ fillPage: true });
  const main = program.window();
  program.request(main.surface, "commit");
  assert.deepEqual(size(program, main), [1000, 800]);
  assert.ok(program.received(main.toplevel, "configure").at(-1)[2].length > 0); // maximized
  program.draw(main.surface, 1000, 800);

  const dialog = program.window();
  program.request(dialog.toplevel, "set_parent", main.toplevel);
  program.request(dialog.surface, "commit");
  assert.deepEqual(size(program, dialog), [0, 0]);
});

test("on touch screens a window that keeps its own size is centered", () => {
  const { program } = start({ fillPage: true });
  const login = program.window();
  program.request(login.surface, "commit");
  program.draw(login.surface, 400, 200);
  assert.deepEqual([login.x, login.y], [300, 300]);
  program.draw(login.surface, 1000, 800); // one that only drew late at the full size
  assert.deepEqual([login.x, login.y], [0, 0]);
});

test("windows cannot leave the canvas and move back when it shrinks", () => {
  const { program, compositor, canvas } = start();
  const window = program.window(400, 200);
  compositor.moveTo(window, 5000, 5000);
  assert.deepEqual([window.x, window.y], [952, 752]);
  compositor.moveTo(window, -5000, -5000);
  assert.deepEqual([window.x, window.y], [-352, 0]);
  compositor.moveTo(window, 900, 700);
  Object.assign(canvas, { clientWidth: 500, clientHeight: 400 });
  compositor.resize();
  assert.deepEqual([window.x, window.y], [452, 352]);
});

test("a dialog is centered on its window and stays above it when the window is clicked", () => {
  const { program, compositor } = start();
  const main = program.window(600, 400);
  const other = program.window(100, 100);
  compositor.moveTo(main, 100, 100);
  const dialog = program.window();
  program.request(dialog.toplevel, "set_parent", main.toplevel);
  program.request(dialog.surface, "commit");
  program.draw(dialog.surface, 200, 100);
  assert.deepEqual([dialog.x, dialog.y], [300, 250]);
  compositor.activate(other);
  compositor.activate(main);
  assert.deepEqual(compositor.windows, [other, main, dialog]);
});

test("a cursor can be shown again without committing new content", () => {
  const { program, compositor } = start();
  const pointer = program.device("wl_pointer");
  const shown = [];
  compositor.onCursor = (image, ...rest) => shown.push([image && image.width, ...rest]);
  const surface = program.surface();
  program.draw(surface, 24, 24);
  program.request(pointer, "set_cursor", 1, surface, 3, 4);
  program.request(pointer, "set_cursor", 1, null, 0, 0);
  program.request(pointer, "set_cursor", 1, surface, 5, 6);
  assert.deepEqual(shown, [[24, 1, 3, 4], [null], [24, 1, 5, 6]]);
});

test("without scaling, the cursor hotspot is converted by the pixel ratio", () => {
  globalThis.devicePixelRatio = 2;
  try {
    const { program, compositor } = start({ unscaled: true });
    let shown;
    compositor.onCursor = (_, ...rest) => (shown = rest);
    const surface = program.surface();
    program.draw(surface, 48, 48);
    program.request(program.device("wl_pointer"), "set_cursor", 1, surface, 24, 24);
    assert.deepEqual(shown, [2, 12, 12]);
  } finally {
    globalThis.devicePixelRatio = 1;
  }
});

test("drags are cancelled at once, and so is replaced clipboard content", () => {
  const { program } = start();
  const device = program.add("wl_data_device", 3);
  const [dragged, first, second] = [1, 2, 3].map(() => program.copied([]));
  program.request(device, "start_drag", dragged);
  program.request(device, "set_selection", first);
  program.request(device, "set_selection", second);
  const cancelled = [dragged, first, second].map((source) => program.received(source, "cancelled").length);
  assert.deepEqual(cancelled, [1, 1, 0]);
});

test("a GPU reset leaves empty textures and requests the pictures again", () => {
  const { program, renderer } = start();
  const { surface } = program.window(400, 200);
  const before = surface.painting.texture;
  renderer.onRestore();
  assert.notEqual(surface.painting.texture, before);
  assert.deepEqual(surface.painting.texture, before);
  assert.deepEqual(program.controls.at(-1), [REFRESH]);
});

test("programs are told when the scale changes", () => {
  const { program, compositor } = start();
  const output = program.add("wl_output", 3);
  globalThis.devicePixelRatio = 2;
  compositor.resize();
  globalThis.devicePixelRatio = 1;
  assert.deepEqual(program.received(output, "scale"), [[2]]);
  drawFrame();
});

test("an object whose number was reused gets no more events", () => {
  const { program } = start();
  const source = program.add("wl_data_source", 3);
  source.remove();
  program.client.add(source.id, "wl_surface", 1);
  source.send("cancelled");
  assert.equal(program.received(source, "cancelled").length, 0);
});
