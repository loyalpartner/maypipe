// waypipe 的传输格式：把一条字节流还原成 Wayland 消息和共享内存，反过来也一样。
// 远端是原版 waypipe，这里相当于它的 `waypipe client`。

const VERSION = 0x11;
const PROTOCOL = 0, INJECT = 1, OPEN_FILE = 2, EXTEND_FILE = 3, OPEN_DMABUF = 4, FILL = 5, DIFF = 6;
const OPEN_READ_PIPE = 7, OPEN_WRITE_PIPE = 8, PIPE_DATA = 10, PIPE_READER_CLOSED = 11, PIPE_END = 12, ACK = 16, RESTART = 17, CLOSE = 18, VERSION_REPLY = 23;

const PIPE_CHUNK = 1 << 17;

/** 远端的一个文件；剪贴板用的管道也算，它的内容在 `Waypipe.pipes` 里。 */
export interface File {
  id: number;
  bytes: Uint8Array;
}

/** 随消息发给程序的文件：给出内容，或者给一个函数，接收程序写进管道的全部内容。 */
export type Outgoing = Uint8Array | ((bytes: Uint8Array<ArrayBuffer>) => void);

export class Waypipe {
  send: (bytes: Uint8Array<ArrayBuffer>) => void;
  onMessage: (view: DataView, files: File[]) => void;
  buffer = new Uint8Array(1 << 16);
  start = 0;
  end = 0;
  connected = false;
  received = 0; // 收到的消息数，旧版 waypipe 要求确认
  acknowledged = 0;
  needsAck = false;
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
      if (![ACK, RESTART, CLOSE].includes(header & 31)) this.received++;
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
    if (((header >> 8) & 7) !== 2) throw new Error("远端的 waypipe 没有用 lz4");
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
        for (let at = 1; at * 4 < message.length; at++) this.queue.push(this.files.get(word(at))!);
        break;
      case OPEN_FILE:
      case OPEN_DMABUF: // 显卡里的画面，传过来的是逐行排列的像素，当普通文件用
        this.files.set(word(1), { id: word(1), bytes: new Uint8Array(word(2)) });
        break;
      case EXTEND_FILE: {
        const file = this.files.get(word(1))!;
        const bytes = new Uint8Array(word(2));
        bytes.set(file.bytes);
        file.bytes = bytes;
        break;
      }
      case FILL: {
        const file = this.files.get(word(1));
        if (file) decompress(message.subarray(16), file.bytes.subarray(word(2), word(3)));
        break;
      }
      case DIFF: {
        const file = this.files.get(word(1));
        if (file) applyDiff(message.subarray(16), file.bytes, word(2), word(3));
        break;
      }
      case OPEN_READ_PIPE:
      case OPEN_WRITE_PIPE:
        this.files.set(word(1), { id: word(1), bytes: new Uint8Array() });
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

  /** 不再使用的文件，之后它的更新会被忽略。 */
  forget(file: File) {
    this.files.delete(file.id);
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
      this.post(FILL, words(id, 0, content.length), storedBlock(content));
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

let scratch = new Uint8Array(1 << 20);

/** 差异由若干段组成，每段是起止位置（以 4 字节为单位）加新内容；最后是文件末尾不足一块的部分。 */
function applyDiff(compressed: Uint8Array, target: Uint8Array, length: number, trailing: number) {
  if (scratch.length < length + trailing) scratch = new Uint8Array((length + trailing) * 2);
  const diff = scratch.subarray(0, length + trailing);
  decompress(compressed, diff);
  const view = new DataView(diff.buffer);
  for (let at = 0; at < length; ) {
    const from = view.getUint32(at, true) * 4;
    const size = view.getUint32(at + 4, true) * 4 - from;
    if (size <= 0) throw new Error("差异数据不对");
    target.set(diff.subarray(at + 8, at + 8 + size), from);
    at += 8 + size;
  }
  if (trailing) target.set(diff.subarray(length), target.length - trailing);
}

/** 解压一个 LZ4 块，正好填满 `target`。 */
export function decompress(source: Uint8Array, target: Uint8Array) {
  let from = 0, to = 0;
  while (from < source.length) {
    const token = source[from++];
    let literals = token >> 4;
    if (literals === 15) {
      let more;
      do literals += more = source[from++]; while (more === 255);
    }
    if (literals > 32) target.set(source.subarray(from, from + literals), to);
    else for (let i = 0; i < literals; i++) target[to + i] = source[from + i];
    from += literals;
    to += literals;
    if (from >= source.length) break;

    const offset = source[from] | (source[from + 1] << 8);
    from += 2;
    let length = (token & 15) + 4;
    if (length === 19) {
      let more;
      do length += more = source[from++]; while (more === 255);
    }
    const end = to + length;
    if (length <= 16) {
      for (; to < end; to++) target[to] = target[to - offset];
      continue;
    }
    // 来源和目标可以重叠，表示重复前面的内容；每次复制已有的部分，长度逐次翻倍。
    const start = to - offset;
    while (to < end) {
      const size = Math.min(to - start, end - to);
      target.copyWithin(to, start, start + size);
      to += size;
    }
  }
  if (to !== target.length) throw new Error(`解压出 ${to} 字节，应为 ${target.length}`);
}

/** 不压缩，只包装成 LZ4 块。 */
export function storedBlock(content: Uint8Array) {
  if (content.length < 15) return Uint8Array.of(content.length << 4, ...content);
  const rest = content.length - 15;
  const extra = Math.floor(rest / 255);
  const block = new Uint8Array(2 + extra + content.length);
  block[0] = 0xf0;
  block.fill(255, 1, 1 + extra);
  block[1 + extra] = rest % 255;
  block.set(content, 2 + extra);
  return block;
}
