// Encodes, decodes and dispatches Wayland messages, independent of any particular feature.
import { PROTOCOL } from "./protocol.ts";
import type { File, Outgoing, Waypipe } from "./waypipe.ts";

const SERVER_IDS = 0xff000000;
// waypipe borrows the top 5 bits of the opcode for the number of files attached to the message.
const OPCODE = 0x7ff, FILE_COUNT_SHIFT = 11;
const encoder = new TextEncoder();
const decoder = new TextDecoder();

// ---- Types derived from the protocol tables ----

type Tables = typeof PROTOCOL;
export type Interface = keyof Tables;
type Message = readonly [name: string, types: string, creates?: Interface | null, destroys?: true];
type Request<T extends Interface> = Tables[T]["requests"][number];
type Event<T extends Interface> = Tables[T]["events"][number];
type Named<M, Name> = Extract<M, readonly [Name, ...unknown[]]>;
export type EventName<T extends Interface> = Event<T>[0];

/** The tables do not say which interface an object argument has; the handlers annotate it. */
type AnyObject = any;
interface Values<New, FileContent> {
  i: number;
  u: number;
  f: number;
  s: string;
  a: Uint8Array;
  o: AnyObject;
  h: FileContent;
  n: New;
}
/** For example, `"us"` becomes `[number, string]`. */
type Args<Types extends string, V> = Types extends `${infer First extends keyof V & string}${infer Rest}`
  ? [V[First], ...Args<Rest, V>]
  : [];
type EventArgs<M> = M extends readonly [string, infer Types extends string, ...unknown[]]
  ? Args<Types, Values<number, Outgoing>>
  : never;
type RequestArgs<M> = M extends readonly [string, infer Types extends string, infer New extends Interface, ...unknown[]]
  ? Args<Types, Values<Resource<New>, File>>
  : M extends readonly [string, infer Types extends string, ...unknown[]]
    ? Args<Types, Values<number, File>>
    : never;

/** `handlers[interface][request](object, ...arguments)` */
export type Handlers = {
  [T in Interface]?: {
    [Name in Request<T>[0]]?: (object: Resource<T>, ...args: RequestArgs<Named<Request<T>, Name>>) => unknown;
  };
};

/** Extra state kept on the objects of each interface, declared by the modules that use it. */
export interface State {}
export type Resource<T extends Interface = Interface> = BaseResource<T> & (T extends keyof State ? State[T] : unknown);

// ---- Implementation ----

class BaseResource<T extends Interface> {
  client: Client;
  id: number;
  type: T;
  version: number;

  constructor(client: Client, id: number, type: T, version: number) {
    this.client = client;
    this.id = id;
    this.type = type;
    this.version = version;
  }

  /** Once an object is destroyed, the program may already have reused its number for a new one. */
  get alive() {
    return (this.client.objects.get(this.id) as unknown) === this;
  }

  /** Sends an event with arguments in protocol order; for files see `Outgoing`. */
  send<Name extends EventName<T>>(name: Name, ...args: EventArgs<Named<Event<T>, Name>>) {
    if (!this.alive) return;
    const events: readonly Message[] = PROTOCOL[this.type].events;
    const opcode = events.findIndex((event) => event[0] === name);
    const [, types, , destroys] = events[opcode];
    this.client.write(this.id, opcode, types, args);
    if (destroys) this.remove();
  }

  remove() {
    this.client.objects.delete(this.id);
    if (this.id < SERVER_IDS) this.client.display.send("delete_id", this.id);
  }
}

export class Client {
  waypipe: Pick<Waypipe, "postMessages" | "fill">;
  /** A message for the forwarder rather than the program */
  control: (...words: number[]) => void;
  handlers: Handlers;
  objects = new Map<number, Resource>();
  nextId = SERVER_IDS;
  display: Resource<"wl_display">;

  constructor(waypipe: Client["waypipe"], control: Client["control"], handlers: Handlers) {
    this.waypipe = waypipe;
    this.control = control;
    this.handlers = handlers;
    this.display = this.add(1, "wl_display", 1);
  }

  add<T extends Interface>(id: number, type: T, version: number): Resource<T> {
    const resource = new BaseResource(this, id, type, version) as Resource<T>;
    this.objects.set(id, resource as unknown as Resource);
    return resource;
  }

  /** An object created by this side rather than the program. */
  create<T extends Interface>(type: T, version: number) {
    return this.add(this.nextId++, type, version);
  }

  all<T extends Interface>(type: T) {
    return [...this.objects.values()].filter((resource) => resource.type === type) as unknown as Resource<T>[];
  }

  receive(view: DataView, files: File[]) {
    const resource = this.objects.get(view.getUint32(0, true));
    const opcode = view.getUint16(4, true) & OPCODE;
    const request: Message | undefined = resource && PROTOCOL[resource.type].requests[opcode];
    if (!resource || !request) return console.warn("unknown request", resource?.type, opcode);
    const [name, types, creates, destroys] = request;

    let at = 8;
    const uint = () => view.getUint32((at += 4) - 4, true);
    const bytes = () => {
      const length = uint();
      const value = new Uint8Array(view.buffer, view.byteOffset + at, length);
      at += (length + 3) & ~3;
      return value;
    };
    const args: unknown[] = [];
    for (const type of types) {
      if (type === "i") args.push(uint() | 0);
      else if (type === "f") args.push((uint() | 0) / 256);
      else if (type === "s") args.push(decoder.decode(bytes().subarray(0, -1)));
      else if (type === "a") args.push(bytes().slice());
      else if (type === "o") args.push(this.objects.get(uint()) ?? null);
      else if (type === "h") args.push(files.shift());
      else if (type === "n" && creates) args.push(this.add(uint(), creates, resource.version));
      else args.push(uint());
    }
    const handlers = this.handlers[resource.type] as Record<string, (...args: unknown[]) => unknown> | undefined;
    const handler = handlers?.[name];
    if (handler) handler(resource, ...args);
    else if (!destroys) console.debug("not handled", resource.type, name, ...args);
    if (destroys) resource.remove();
  }

  write(id: number, opcode: number, types: string, args: any[]) {
    const parts: Uint8Array[] = [];
    const files: Outgoing[] = [];
    let length = 8;
    [...types].forEach((type, index) => {
      const value = args[index];
      if (type === "h") return files.push(value);
      let part: Uint8Array;
      if (type === "s" || type === "a") {
        const content: Uint8Array = type === "s" ? encoder.encode(value + "\0") : value;
        part = new Uint8Array(4 + ((content.length + 3) & ~3));
        new DataView(part.buffer).setUint32(0, content.length, true);
        part.set(content, 4);
      } else {
        const number = type === "f" ? Math.round(value * 256) : type === "o" ? (value?.id ?? 0) : value;
        part = new Uint8Array(new Int32Array([number]).buffer);
      }
      parts.push(part);
      length += part.length;
    });
    const message = new Uint8Array(length);
    const view = new DataView(message.buffer);
    view.setUint32(0, id, true);
    view.setUint32(4, (length << 16) | (files.length << FILE_COUNT_SHIFT) | opcode, true);
    let at = 8;
    for (const part of parts) {
      message.set(part, at);
      at += part.length;
    }
    this.waypipe.postMessages(message, files);
  }
}
