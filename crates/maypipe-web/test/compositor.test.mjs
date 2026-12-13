import assert from "node:assert/strict";
import { test } from "node:test";
import { drawFrame, start } from "./setup.mjs";

const size = (program, window) => program.received(window.toplevel, "configure").at(-1).slice(0, 2);

const REFRESH = 3;

test("一打开就最大化的窗口，还原后由程序决定大小并居中", () => {
  const { program } = start();
  const window = program.window();
  program.request(window.toplevel, "set_maximized");
  program.request(window.surface, "commit");
  assert.deepEqual(size(program, window), [1000, 800]);
  program.draw(window.surface, 1000, 800);
  program.request(window.toplevel, "unset_maximized");
  assert.deepEqual(size(program, window), [0, 0]);

  program.draw(window.surface, 1000, 800); // 还没确认，不移动
  assert.deepEqual([window.x, window.y], [0, 0]);
  program.request(window.xdg, "ack_configure", program.received(window.xdg, "configure").at(-1)[0]);
  program.draw(window.surface, 400, 200);
  assert.deepEqual([window.x, window.y], [300, 300]);
});

test("没有最大化过的窗口请求还原，大小和位置不变", () => {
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

test("桌面模式下窗口铺满画布", () => {
  const { program } = start({ desktop: true });
  const window = program.window();
  program.request(window.surface, "commit");
  assert.deepEqual(size(program, window), [1000, 800]);
});

test("窗口拖不出画布，画布变小时移回来", () => {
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

test("对话框在所属窗口中间，点击所属窗口后仍在它上面", () => {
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

test("光标不用重新提交内容也能再次显示", () => {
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

test("不缩放时光标的热点按像素比例换算", () => {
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

test("拖放立即取消，被换掉的剪贴板内容也收到取消", () => {
  const { program } = start();
  const device = program.add("wl_data_device", 3);
  const [dragged, first, second] = [1, 2, 3].map(() => program.copied([]));
  program.request(device, "start_drag", dragged);
  program.request(device, "set_selection", first);
  program.request(device, "set_selection", second);
  const cancelled = [dragged, first, second].map((source) => program.received(source, "cancelled").length);
  assert.deepEqual(cancelled, [1, 1, 0]);
});

test("显卡重置后换成空的贴图，并请求重新发送画面", () => {
  const { program, renderer } = start();
  const { surface } = program.window(400, 200);
  const before = surface.painting.texture;
  renderer.onRestore();
  assert.notEqual(surface.painting.texture, before);
  assert.deepEqual(surface.painting.texture, before);
  assert.deepEqual(program.controls.at(-1), [REFRESH]);
});

test("缩放比例改变时通知程序", () => {
  const { program, compositor } = start();
  const output = program.add("wl_output", 3);
  globalThis.devicePixelRatio = 2;
  compositor.resize();
  globalThis.devicePixelRatio = 1;
  assert.deepEqual(program.received(output, "scale"), [[2]]);
  drawFrame();
});

test("对象销毁后编号被重用，不会再收到事件", () => {
  const { program } = start();
  const source = program.add("wl_data_source", 3);
  source.remove();
  program.client.add(source.id, "wl_surface", 1);
  source.send("cancelled");
  assert.equal(program.received(source, "cancelled").length, 0);
});
