// A fake browser environment, plus a Wayland program that calls the compositor directly.
globalThis.devicePixelRatio = 1;
globalThis.ImageData ??= class {
  constructor(width, height) {
    Object.assign(this, { width, height, data: new Uint8ClampedArray(width * height * 4) });
  }
};
let frames = [];
globalThis.requestAnimationFrame = (callback) => frames.push(callback);
export const drawFrame = () => frames.splice(0).forEach((callback) => callback(0));

class Target {
  listeners = {};
  addEventListener(name, listener) {
    this.listeners[name] = listener;
  }
  fire(name, event = {}) {
    this.listeners[name]({ preventDefault() {}, timeStamp: 0, pointerId: 1, getModifierState: () => false, ...event });
  }
}

const { Compositor } = await import("../static/compositor.ts");
const { stored } = await import("../static/waypipe.ts");
const page = new Target();
globalThis.addEventListener = page.addEventListener.bind(page);
Object.defineProperty(globalThis, "navigator", { value: { platform: "MacIntel" }, configurable: true });
const { Input } = await import("../static/input.ts");
const { Ime } = await import("../static/ime.ts");
const { Selection } = await import("../static/selection.ts");
const { TextInputs } = await import("../static/text_input.ts");

export function start(options) {
  const canvas = Object.assign(new Target(), { clientWidth: 1000, clientHeight: 800, setPointerCapture() {} });
  const renderer = {
    canvas,
    painted: [], // what was drawn: [texture, pixels or video frame, areas]
    create: (width, height, opaque) => ({ width, height, opaque }),
    upload(texture, pixels, rects) {
      this.painted.push([texture, pixels, rects]);
    },
    paintVideo(texture, frame, rects) {
      this.painted.push([texture, frame, rects]);
    },
    read: ({ width, height }) => new Uint8Array(width * height * 4).fill(255),
    remove() {},
    draw() {},
  };
  const compositor = new Compositor(renderer, "", options);
  const selection = new Selection(compositor);
  const textInputs = new TextInputs(compositor);
  const box = Object.assign(new Target(), {
    ...{ value: "", selectionStart: 0, selectionEnd: 0, style: {} },
    focus: () => (document.activeElement = box),
    blur() {
      if (document.activeElement !== box) return;
      document.activeElement = null;
      if (ime.composing) box.fire("compositionend", { data: box.value });
    },
  });
  globalThis.document = { activeElement: null };
  const ime = new Ime(compositor, box, [textInputs]);
  const input = new Input(compositor, canvas, selection, textInputs, ime);
  return { selection, textInputs, box, ime, canvas, page, renderer, compositor, input, program: new Program(compositor) };
}

class Program {
  constructor(compositor) {
    this.compositor = compositor;
    this.controls = []; // messages for the forwarder
    this.client = compositor.addClient(
      { postMessages() {}, fill: (file, bytes) => (file.received = new TextDecoder().decode(bytes)) },
      (...words) => this.controls.push(words),
    );
    this.nextId = 2;
    this.events = []; // events received: [object, name, ...arguments]
    this.seat = this.add("wl_seat", 9);
    this.offers = new Map(); // clipboard: object → types it can provide
    const create = this.client.create.bind(this.client);
    this.client.create = (type, version) => {
      const object = create(type, version);
      if (type === "wl_data_offer") {
        const mimes = [];
        this.offers.set(object, mimes);
        object.send = (_, mime) => mimes.push(mime);
      }
      return object;
    };
  }

  add(type, version = 1) {
    const object = this.client.add(this.nextId++, type, version);
    const { events } = this;
    const send = object.send;
    object.send = function (name, ...args) {
      if (this.alive) events.push([this, name, ...args]);
      send.call(this, name, ...args);
    };
    return object;
  }

  request(object, name, ...args) {
    this.compositor.handlers[object.type][name](object, ...args);
  }

  create(type, from, name, ...args) {
    const object = this.add(type, from.version);
    this.request(from, name, object, ...args);
    return object;
  }

  device(type) {
    return this.create(type, this.seat, type === "wl_pointer" ? "get_pointer" : "get_keyboard");
  }

  /** Prepares content to copy, without putting it on the clipboard yet. */
  copied(mimes) {
    const source = this.create("wl_data_source", this.add("wl_data_device_manager", 3), "create_data_source");
    for (const mime of mimes) this.request(source, "offer", mime);
    return source;
  }

  surface() {
    return this.create("wl_surface", this.add("wl_compositor", 6), "create_surface");
  }

  draw(surface, width, height) {
    this.update(surface, { width, height, rects: [[0, 0, width, height]], data: stored(new Uint8Array(width * height * 4)) });
    this.request(surface, "attach", this.add("wl_buffer"));
    this.request(surface, "commit");
  }

  /** A picture from the forwarder. */
  update(surface, update) {
    this.compositor.update(this.client, { surface: surface.id, opaque: true, video: false, key: false, ...update });
  }

  /** A new window, drawn right away if a size is given. */
  window(width, height) {
    const surface = this.surface();
    const xdg = this.add("xdg_surface");
    this.request(this.add("xdg_wm_base"), "get_xdg_surface", xdg, surface);
    const toplevel = this.create("xdg_toplevel", xdg, "get_toplevel");
    const window = toplevel.window;
    if (width) {
      this.request(surface, "commit");
      this.draw(surface, width, height);
    }
    return window;
  }

  /** The arguments of the `name` events an object received. */
  received(object, name) {
    return this.events.filter((event) => event[0] === object && event[1] === name).map((event) => event.slice(2));
  }
}
