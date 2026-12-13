import assert from "node:assert/strict";
import { test } from "node:test";
import { zstdDecompressSync } from "node:zlib";
import { Waypipe, decompress, stored } from "../static/waypipe.ts";

const bytes = (...values) => new Uint8Array(new Uint32Array(values).buffer);
const join = (...parts) => Uint8Array.from(parts.flatMap((part) => [...part]));

/** One waypipe message: length and type, then the content, padded to 4 bytes. */
function frame(type, ...parts) {
  const body = join(...parts);
  const length = body.length + 4;
  return join(bytes(length * 32 + type), body, new Uint8Array(-length & 3));
}

// protocol version 0x11, zstd
const GREETING = join(bytes((1 << 16) | (3 << 8) | (1 << 3)), new Uint8Array(12));

test("wrapped but uncompressed content decodes to the original", () => {
  for (const length of [0, 1, 5000, 1 << 17, (1 << 17) + 1, 400000]) {
    const content = Uint8Array.from({ length }, (_, i) => i * 7);
    assert.deepEqual(decompress(stored(content), length), content);
    // the standard implementation accepts it too
    assert.deepEqual(new Uint8Array(zstdDecompressSync(stored(content))), content);
  }
});

test("messages and pictures are correct however the data is split", () => {
  const message = bytes(5, 8 << 16);
  const stream = join(
    GREETING,
    frame(2, bytes(1, 10)),
    frame(5, bytes(1)),
    frame(1, bytes(1)),
    frame(31, bytes(3, 20, 10, 1 + 2, 2, 0, 0, 20, 5, 0, 5, 10, 5), [7, 8, 9]),
    frame(0, message),
  );
  for (const step of [1, 7, stream.length]) {
    const received = [], updates = [];
    const waypipe = new Waypipe(() => {}, (view, files) => received.push([view.getUint32(0, true), files.shift().id]));
    waypipe.onUpdate = (update) => updates.push({ ...update, data: [...update.data] });
    for (let at = 0; at < stream.length; at += step) waypipe.receive(stream.subarray(at, at + step));
    assert.deepEqual(received, [[5, 1]]);
    const rects = [[0, 0, 20, 5], [0, 5, 10, 5]];
    const flags = { opaque: true, video: true, key: false };
    assert.deepEqual(updates, [{ surface: 3, width: 20, height: 10, ...flags, rects, data: [7, 8, 9] }]);
    assert.equal(waypipe.received, 4); // pictures do not come from waypipe and must not be counted
  }
});

test("pipes carry complete content in both directions", async () => {
  const sent = [];
  const waypipe = new Waypipe((message) => sent.push(message), () => {});
  const messages = () => sent.splice(0).map((message) => [message[0] & 31, message.slice(4, new Uint32Array(message.slice(0, 4).buffer)[0] >>> 5)]);
  waypipe.receive(GREETING);
  messages();

  const content = new Promise((done) => waypipe.postMessages(new Uint8Array(), [done]));
  const [[open, id]] = messages();
  assert.equal(open, 7);
  waypipe.receive(frame(10, id, Uint8Array.of(1, 2, 3)));
  waypipe.receive(frame(10, id, Uint8Array.of(4)));
  waypipe.receive(frame(12, id));
  assert.deepEqual(await content, Uint8Array.of(1, 2, 3, 4));

  waypipe.receive(frame(7, bytes(5)));
  const file = waypipe.files.get(5);
  const large = Uint8Array.from({ length: 300_001 }, (_, i) => i);
  waypipe.fill(file, large);
  const written = messages();
  assert.deepEqual(written.map(([type]) => type), [10, 10, 10, 12]);
  assert.deepEqual(join(...written.map(([, body]) => body.slice(4))), large);

  waypipe.receive(frame(7, bytes(6)));
  const closed = waypipe.files.get(6);
  waypipe.receive(frame(11, bytes(6)));
  waypipe.fill(closed, large);
  assert.equal(sent.length, 0);
});

test("whoever waits for content gets nothing when the connection closes", async () => {
  const waypipe = new Waypipe(() => {}, () => {});
  const content = new Promise((done) => waypipe.postMessages(new Uint8Array(), [done]));
  waypipe.close();
  assert.equal((await content).length, 0);
});
