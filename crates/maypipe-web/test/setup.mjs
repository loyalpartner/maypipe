// 模拟浏览器环境，并提供一个直接调用合成器的 Wayland 程序。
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
const page = new Target();
globalThis.addEventListener = page.addEventListener.bind(page);
Object.defineProperty(globalThis, "navigator", { value: { platform: "MacIntel" }, configurable: true });
const { Input } = await import("../static/input.ts");
const { Ime } = await import("../static/ime.ts");
const { TextInputs } = await import("../static/text_input.ts");

export function start(options) {
  const canvas = Object.assign(new Target(), { clientWidth: 1000, clientHeight: 800, setPointerCapture() {} });
  const renderer = {
    canvas,
    uploads: 0,
    upload(_, { width, height }) {
      this.uploads++;
      return { width, height };
    },
    read: ({ width, height }) => new Uint8Array(width * height * 4).fill(255),
    remove() {},
    draw() {},
  };
  const compositor = new Compositor(renderer, "", options);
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
  const input = new Input(compositor, canvas, textInputs, ime);
  return { box, ime, canvas, page, renderer, compositor, input, program: new Program(compositor) };
}

class Program {
  constructor(compositor) {
    this.compositor = compositor;
    this.client = compositor.addClient({ postMessages() {}, forget() {} });
    this.nextId = 2;
    this.events = []; // 收到的事件：[对象, 名称, ...参数]
    this.seat = this.add("wl_seat", 9);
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

  surface() {
    return this.create("wl_surface", this.add("wl_compositor", 6), "create_surface");
  }

  draw(surface, width, height) {
    this.request(surface, "attach", Object.assign(this.add("wl_buffer"), { width, height }));
    this.request(surface, "commit");
  }

  /** 新窗口；给了大小就立刻画出来。 */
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

  /** 某个对象收到的 `name` 事件的参数。 */
  received(object, name) {
    return this.events.filter((event) => event[0] === object && event[1] === name).map((event) => event.slice(2));
  }
}
