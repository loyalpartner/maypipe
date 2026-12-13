import assert from "node:assert/strict";
import { test } from "node:test";
import { Waypipe, decompress, storedBlock } from "../static/waypipe.ts";

const bytes = (...values) => new Uint8Array(new Uint32Array(values).buffer);
const join = (...parts) => Uint8Array.from(parts.flatMap((part) => [...part]));

/** 一条 waypipe 消息：长度和类型，加内容，补齐到 4 字节。 */
function frame(type, ...parts) {
  const body = join(...parts);
  const length = body.length + 4;
  return join(bytes(length * 32 + type), body, new Uint8Array(-length & 3));
}

// 协议版本 0x11，lz4
const GREETING = join(bytes((1 << 16) | (2 << 8) | (1 << 3)), new Uint8Array(12));

test("不压缩的 LZ4 块能解回原样", () => {
  for (const length of [0, 1, 14, 15, 16, 269, 270, 271, 5000]) {
    const content = Uint8Array.from({ length }, (_, i) => i * 7);
    const restored = new Uint8Array(length);
    decompress(storedBlock(content), restored);
    assert.deepEqual(restored, content);
  }
});

test("解压时来源可以和目标重叠", () => {
  // 2 个原样字节，再从 2 字节前复制 20 个，最后 1 个原样字节
  const restored = new Uint8Array(23);
  decompress(Uint8Array.of(0x2f, 1, 2, 2, 0, 1, 0x10, 9), restored);
  assert.deepEqual([...restored], [...Array(11)].flatMap(() => [1, 2]).concat(9));
});

test("数据不管怎么分段，文件内容和消息都正确", () => {
  const content = Uint8Array.from({ length: 10 }, (_, i) => i);
  // 差异：第 1 个 4 字节换成 9 9 9 9，末尾 2 字节换成 7 7
  const diff = join(bytes(1, 2), [9, 9, 9, 9], [7, 7]);
  const message = bytes(5, 8 << 16);
  const stream = join(
    GREETING,
    frame(2, bytes(1, 10)),
    frame(5, bytes(1, 0, 10), storedBlock(content)),
    frame(6, bytes(1, 12, 2), storedBlock(diff)),
    frame(1, bytes(1)),
    frame(0, message),
  );
  for (const step of [1, 7, stream.length]) {
    const received = [];
    const waypipe = new Waypipe(() => {}, (view, files) => received.push([view.getUint32(0, true), files.shift()]));
    for (let at = 0; at < stream.length; at += step) waypipe.receive(stream.subarray(at, at + step));
    assert.equal(received.length, 1);
    assert.equal(received[0][0], 5);
    assert.deepEqual([...received[0][1].bytes], [0, 1, 2, 3, 9, 9, 9, 9, 7, 7]);
  }
});

test("管道两个方向的内容都完整", async () => {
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

test("连接断开时，正在等内容的一方收到空内容", async () => {
  const waypipe = new Waypipe(() => {}, () => {});
  const content = new Promise((done) => waypipe.postMessages(new Uint8Array(), [done]));
  waypipe.close();
  assert.equal((await content).length, 0);
});
