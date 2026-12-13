// waypipe's wire format: turns a byte stream back into Wayland messages and shared memory, and the
// reverse. The remote side runs the original waypipe; this plays the part of `waypipe client`.
import type { Rect } from "./renderer.ts";
import { ZSTDDecoder } from "zstddec";

const zstd = new ZSTDDecoder();
await zstd.init();

const VERSION = 0x11;
const PROTOCOL = 0, INJECT = 1, OPEN_FILE = 2, FILL = 5;
const OPEN_READ_PIPE = 7, OPEN_WRITE_PIPE = 8, PIPE_DATA = 10, PIPE_READER_CLOSED = 11, PIPE_END = 12, ACK = 16, RESTART = 17, CLOSE = 18, VERSION_REPLY = 23;
// Added by the forwarder, not part of waypipe, see src/screen.rs
const PICTURE = 31;
const OPAQUE = 1, VIDEO = 2, KEY = 4;

const PIPE_CHUNK = 1 << 17;

/**
 * A file on the remote side. The forwarder handles the shared memory that holds pictures; only
 * clipboard pipes are used here.
 */
export interface File {
  id: number;
}

/** A surface's picture changed. */
export interface Update {
  surface: number;
  width: number;
  height: number;
  opaque: boolean;
  /** `data` is an H.264 frame, otherwise compressed pixels */
  video: boolean;
  /** The first frame of a new video stream */
  key: boolean;
  /** Only these areas are updated */
  rects: Rect[];
  data: Uint8Array;
}

/**
 * A file sent to the program with a message: either its content, or a function that receives
 * everything the program writes into the pipe.
 */
export type Outgoing = Uint8Array | ((bytes: Uint8Array<ArrayBuffer>) => void);

export class Waypipe {
  send: (bytes: Uint8Array<ArrayBuffer>) => void;
  onMessage: (view: DataView, files: File[]) => void;
  onUpdate: (update: Update) => void = () => {};
  buffer = new Uint8Array(1 << 16);
  start = 0;
  end = 0;
  connected = false;
  received = 0; // messages received; older versions of waypipe want them acknowledged
  acknowledged = 0;
  needsAck = false;
  /** Pipes the program is reading from */
  files = new Map<number, File>();
  /** Pipes the program is writing to */
  pipes = new Map<number, { chunks: Uint8Array<ArrayBuffer>[]; done: (bytes: Uint8Array<ArrayBuffer>) => void }>();
  queue: File[] = []; // files the remote side attached to messages
  nextId = -1; // numbers from the display side are negative

  /**
   * `send(bytes)` sends to the remote side; `onMessage(view, files)` receives a Wayland message,
   * where `files` are the queued files.
   */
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
    if (((header >> 8) & 7) !== 3) throw new Error("the remote waypipe does not use zstd");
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
          if (length < 8) throw new Error("wrong length of a Wayland message");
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

  /**
   * The connection is gone and unfinished content is dropped, but whoever is waiting has to know.
   */
  close() {
    for (const { done } of this.pipes.values()) done(new Uint8Array());
    this.pipes.clear();
  }

  /** Sends Wayland messages. `files` are the files to attach. */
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

  /** Writes content to the pipe the program is reading from, then closes it. */
  fill(file: File, bytes: Uint8Array) {
    if (!this.files.delete(file.id)) return; // the program has stopped reading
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

/** `Blob.bytes()` needs a very recent browser. */
export async function bytesOf(blob: Blob) {
  return new Uint8Array(await blob.arrayBuffer());
}

function words(...values: number[]) {
  return new Uint8Array(new Int32Array(values).buffer);
}

export function decompress(source: Uint8Array, length: number) {
  const content = zstd.decode(source, length);
  if (content.length !== length) throw new Error(`decompressed ${content.length} bytes instead of ${length}`);
  return content;
}

const BLOCK = 1 << 17;

/**
 * Wraps data as zstd (RFC 8878) without compressing it: frame header, content size, then a number
 * of raw blocks.
 */
export function stored(content: Uint8Array) {
  const blocks = Math.max(1, Math.ceil(content.length / BLOCK));
  const frame = new Uint8Array(9 + blocks * 3 + content.length);
  const view = new DataView(frame.buffer);
  view.setUint32(0, 0xfd2fb528, true);
  frame[4] = 0xa0; // single segment, 4-byte size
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
