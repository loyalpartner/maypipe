// waypipe 的传输格式：把一条字节流还原成 Wayland 消息和共享内存，反过来也一样。
// 远端是原版 waypipe，这里相当于它的 `waypipe client`。
import type { Rect } from "./renderer.ts";
import { ZSTDDecoder } from "zstddec";

const zstd = new ZSTDDecoder();
await zstd.init();

const VERSION = 0x11;
const PROTOCOL = 0, INJECT = 1, OPEN_FILE = 2, FILL = 5;
const OPEN_READ_PIPE = 7, OPEN_WRITE_PIPE = 8, PIPE_DATA = 10, PIPE_READER_CLOSED = 11, PIPE_END = 12, ACK = 16, RESTART = 17, CLOSE = 18, VERSION_REPLY = 23;
// 这一种是转发程序加的，不是 waypipe 的，见 src/screen.rs
const PICTURE = 31;
const OPAQUE = 1, VIDEO = 2, KEY = 4;

const PIPE_CHUNK = 1 << 17;

/** 远端的一个文件。画面所在的共享内存由转发程序处理，这里只用到剪贴板的管道。 */
export interface File {
  id: number;
}

/** 某个 surface 的画面有了变化。 */
export interface Update {
  surface: number;
  width: number;
  height: number;
  opaque: boolean;
  /** `data` 是一帧 H.264，否则是压缩过的像素 */
  video: boolean;
  /** 新的一路视频的第一帧 */
  key: boolean;
  /** 只更新这些范围 */
  rects: Rect[];
  data: Uint8Array;
}

/** 随消息发给程序的文件：给出内容，或者给一个函数，接收程序写进管道的全部内容。 */
export type Outgoing = Uint8Array | ((bytes: Uint8Array<ArrayBuffer>) => void);

export class Waypipe {
  send: (bytes: Uint8Array<ArrayBuffer>) => void;
  onMessage: (view: DataView, files: File[]) => void;
  onUpdate: (update: Update) => void = () => {};
  buffer = new Uint8Array(1 << 16);
  start = 0;
  end = 0;
  connected = false;
  received = 0; // 收到的消息数，旧版 waypipe 要求确认
  acknowledged = 0;
  needsAck = false;
  /** 程序正在读的管道 */
  files = new Map<number, File>();
  /** 程序正在写的管道 */
  pipes = new Map<number, { chunks: Uint8Array<ArrayBuffer>[]; done: (bytes: Uint8Array<ArrayBuffer>) => void }>();
  queue: File[] = []; // 远端随消息附带的文件
  nextId = -1; // 显示端的编号为负

  /** `send(bytes)` 发往远端；`onMessage(view, files)` 收到一条 Wayland 消息，`files` 是排队中的文件。 */
  constructor(send: Waypipe["send"], onMessage: Waypipe["onMessage"]) {
    this.send = send;
    this.onMessage = onMessage;
  }

  receive(chunk: Uint8Array) {
    if (this.end + chunk.length > this.buffer.length) {
      const length = this.end - this.start;
      const space = length + chunk.length;
      const target = space > this.buffer.length / 2 ? new Uint8Array(space * 2) : this.buffer;
      target.set(this.buffer.subarray(this.start, this.end));
      this.buffer = target;
      this.start = 0;
      this.end = length;
    }
    this.buffer.set(chunk, this.end);
    this.end += chunk.length;
    const view = new DataView(this.buffer.buffer);

    if (!this.connected) {
      if (this.end - this.start < 16) return;
      this.greet(view.getUint32(this.start, true));
      this.start += 16;
    }
    while (this.end - this.start >= 4) {
      const header = view.getUint32(this.start, true);
      const length = header >>> 5;
      const padded = (length + 3) & ~3;
      if (this.end - this.start < padded) return;
      this.handle(header & 31, this.buffer.subarray(this.start, this.start + length));
      this.start += padded;
      if (![ACK, RESTART, CLOSE, PICTURE].includes(header & 31)) this.received++;
    }
  }

  acknowledge() {
    if (this.needsAck && this.received !== this.acknowledged) {
      this.acknowledged = this.received;
      this.post(ACK, words(this.received));
    }
  }

  greet(header: number) {
    this.connected = true;
    const version = (((header >> 16) & 0xff) << 4) | ((header >> 3) & 0xf);
    if (((header >> 8) & 7) !== 3) throw new Error("远端的 waypipe 没有用 zstd");
    this.needsAck = version <= 0x10;
    if (!this.needsAck) this.post(VERSION_REPLY, words(Math.min(version, VERSION)));
  }

  handle(type: number, message: Uint8Array) {
    const view = new DataView(message.buffer, message.byteOffset, message.byteLength);
    const word = (index: number) => view.getInt32(index * 4, true);
    switch (type) {
      case PROTOCOL:
        for (let at = 4; at < message.length; ) {
          const length = view.getUint16(at + 6, true);
          if (length < 8) throw new Error("Wayland 消息长度不对");
          this.onMessage(new DataView(message.buffer, message.byteOffset + at, length), this.queue);
          at += length;
        }
        break;
      case INJECT:
        for (let at = 1; at * 4 < message.length; at++) this.queue.push(this.files.get(word(at)) ?? { id: word(at) });
        break;
      case PICTURE: {
        const [surface, width, height, flags, count] = [1, 2, 3, 4, 5].map(word);
        const rects = Array.from({ length: count }, (_, i) => [0, 1, 2, 3].map((j) => word(6 + i * 4 + j)) as Rect);
        const [opaque, video, key] = [OPAQUE, VIDEO, KEY].map((flag) => (flags & flag) !== 0);
        this.onUpdate({ surface, width, height, opaque, video, key, rects, data: message.slice(24 + count * 16) });
        break;
      }
      case OPEN_READ_PIPE:
      case OPEN_WRITE_PIPE:
        this.files.set(word(1), { id: word(1) });
        break;
      case PIPE_DATA:
        this.pipes.get(word(1))?.chunks.push(message.slice(8));
        break;
      case PIPE_END: {
        const pipe = this.pipes.get(word(1));
        this.pipes.delete(word(1));
        if (pipe) void bytesOf(new Blob(pipe.chunks)).then(pipe.done);
        break;
      }
      case PIPE_READER_CLOSED:
        this.files.delete(word(1));
        break;
    }
  }

  /** 连接断了，没传完的内容不要了，但要让等着的一方知道。 */
  close() {
    for (const { done } of this.pipes.values()) done(new Uint8Array());
    this.pipes.clear();
  }

  /** 发送 Wayland 消息。`files` 是要附带的文件。 */
  postMessages(bytes: Uint8Array, files: Outgoing[] = []) {
    const ids = files.map((content) => {
      const id = this.nextId--;
      if (typeof content === "function") {
        this.pipes.set(id, { chunks: [], done: content });
        this.post(OPEN_READ_PIPE, words(id));
        return id;
      }
      this.post(OPEN_FILE, words(id, content.length));
      this.post(FILL, words(id, 0, content.length), stored(content));
      return id;
    });
    if (ids.length) this.post(INJECT, words(...ids));
    this.post(PROTOCOL, bytes);
  }

  /** 把内容写进程序正在读的管道，然后关闭。 */
  fill(file: File, bytes: Uint8Array) {
    if (!this.files.delete(file.id)) return; // 程序已经不读了
    for (let at = 0; at < bytes.length; at += PIPE_CHUNK) {
      this.post(PIPE_DATA, words(file.id), bytes.subarray(at, at + PIPE_CHUNK));
    }
    this.post(PIPE_END, words(file.id));
  }

  post(type: number, ...parts: Uint8Array[]) {
    const length = parts.reduce((sum, part) => sum + part.length, 4);
    const message = new Uint8Array((length + 3) & ~3);
    message.set(words((length << 5) | type));
    let at = 4;
    for (const part of parts) {
      message.set(part, at);
      at += part.length;
    }
    this.send(message);
  }
}

/** `Blob.bytes()` 要很新的浏览器才有。 */
export async function bytesOf(blob: Blob) {
  return new Uint8Array(await blob.arrayBuffer());
}

function words(...values: number[]) {
  return new Uint8Array(new Int32Array(values).buffer);
}

export function decompress(source: Uint8Array, length: number) {
  const content = zstd.decode(source, length);
  if (content.length !== length) throw new Error(`解压出 ${content.length} 字节，应为 ${length}`);
  return content;
}

const BLOCK = 1 << 17;

/** 不压缩，只包装成 zstd 的格式（RFC 8878）：文件头、内容长度，再是若干原样的块。 */
export function stored(content: Uint8Array) {
  const blocks = Math.max(1, Math.ceil(content.length / BLOCK));
  const frame = new Uint8Array(9 + blocks * 3 + content.length);
  const view = new DataView(frame.buffer);
  view.setUint32(0, 0xfd2fb528, true);
  frame[4] = 0xa0; // 只有一段，长度占 4 字节
  view.setUint32(5, content.length, true);
  for (let i = 0, to = 9; i < blocks; i++) {
    const block = content.subarray(i * BLOCK, (i + 1) * BLOCK);
    const last = i === blocks - 1 ? 1 : 0;
    const header = (block.length << 3) | last;
    frame.set([header, header >> 8, header >> 16], to);
    frame.set(block, to + 3);
    to += 3 + block.length;
  }
  return frame;
}
