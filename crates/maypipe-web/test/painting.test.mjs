import assert from "node:assert/strict";
import { test } from "node:test";
import { start } from "./setup.mjs";
import { stored } from "../static/waypipe.ts";

const SHOWN = 1, PLAYS_VIDEO = 2, REFRESH = 3;
const SIZE = { width: 400, height: 200 };
const WHOLE = [[0, 0, 400, 200]], CORNER = [[0, 0, 1, 1]];

let decoders = [];
globalThis.EncodedVideoChunk = class {
  constructor(chunk) {
    Object.assign(this, chunk);
  }
};
globalThis.VideoDecoder = class {
  state = "unconfigured";
  chunks = [];
  constructor(callbacks) {
    Object.assign(this, callbacks);
    decoders.push(this);
  }
  configure() {
    this.state = "configured";
  }
  decode(chunk) {
    this.chunks.push(chunk.type);
  }
  close() {
    this.state = "closed";
  }
};

function window() {
  decoders = [];
  const { program, renderer } = start();
  const { surface } = program.window(SIZE.width, SIZE.height);
  renderer.painted.length = program.controls.length = 0;
  const video = (key) => program.update(surface, { ...SIZE, video: true, key, rects: WHOLE, data: new Uint8Array() });
  const lossless = (value) => program.update(surface, { ...SIZE, rects: CORNER, data: stored(Uint8Array.of(value, 0, 0, 0)) });
  const painted = () => renderer.painted.map(([, content]) => content.name ?? content[0]);
  const frame = (name) => ({ name, closed: false, close() { this.closed = true; } });
  return { program, surface, video, lossless, painted, frame };
}

test("视频后面的更新等视频解码完再画", () => {
  const { program, video, lossless, painted, frame } = window();
  lossless(1);
  video(true);
  lossless(2);
  video(false);
  assert.deepEqual(painted(), [1]);
  const [decoder] = decoders;
  assert.deepEqual(decoder.chunks, ["key", "delta"]);
  const first = frame("第一帧");
  decoder.output(first);
  assert.deepEqual(painted(), [1, "第一帧", 2]);
  assert.ok(first.closed);
  decoder.output(frame("第二帧"));
  assert.deepEqual(painted(), [1, "第一帧", 2, "第二帧"]);
  assert.deepEqual(program.controls, Array(4).fill([SHOWN]));
});

test("大小改变后不再画以前的视频，每份更新仍然都有确认", () => {
  const { program, surface, video, painted, frame } = window();
  video(true);
  video(false);
  program.draw(surface, 500, 300);
  assert.equal(decoders[0].state, "closed");
  const late = frame("迟到的");
  decoders[0].output(late);
  assert.ok(late.closed);
  assert.deepEqual(painted(), [0]);
  assert.deepEqual(program.controls, Array(3).fill([SHOWN]));
});

test("视频解码失败就重新要画面，失败三次后只用无损", () => {
  const { program, video, lossless, painted } = window();
  for (let i = 0; i < 3; i++) {
    video(true);
    decoders.at(-1).error(new Error("坏了"));
    video(false); // 失败前已经发出的
  }
  lossless(3);
  assert.deepEqual(painted(), [3]);
  const failure = [[SHOWN], [REFRESH], [SHOWN]];
  assert.deepEqual(program.controls, [...failure, ...failure, [SHOWN], [PLAYS_VIDEO, 0], [REFRESH], [SHOWN], [SHOWN]]);
});

test("解码器一直没有结果时也算失败", ({ mock }) => {
  mock.timers.enable({ apis: ["setTimeout"] });
  const { program, video, lossless, painted } = window();
  video(true);
  lossless(1);
  mock.timers.tick(5000);
  assert.deepEqual(painted(), []);
  assert.deepEqual(program.controls, [[SHOWN], [SHOWN], [REFRESH]]);
  lossless(2);
  mock.timers.tick(5000);
  assert.deepEqual(painted(), [2]);
  assert.deepEqual(program.controls.slice(3), [[SHOWN]]);
});
