// Wayland 服务端：surface、窗口、弹出菜单和输入设备。所有程序的窗口都在一块画布上。
import type { Layer, Picture, Rect, Renderer, Texture } from "./renderer.ts";
import { Client, type Handlers, type Resource } from "./wayland.ts";
import type { File } from "./waypipe.ts";

const GLOBALS = [
  ["wl_compositor", 6],
  ["wl_subcompositor", 1],
  ["wl_shm", 1],
  ["wl_data_device_manager", 3],
  ["wl_seat", 9],
  ["wl_output", 3],
  ["xdg_wm_base", 6],
  ["zwp_linux_dmabuf_v1", 4],
  ["zwp_text_input_manager_v3", 1],
] as const;
const ARGB8888 = 0, XRGB8888 = 1;
// 显卡画面的格式。远端的 waypipe 会换成它自己的显卡支持的排列方式，这里只需写明颜色格式。
const DMABUF_FORMATS = ["AR24", "XR24"].map((name) => new DataView(new TextEncoder().encode(name).buffer).getUint32(0, true));
const DMABUF_DEVICE = new Uint8Array(new BigUint64Array([0xe280n]).buffer);
const POINTER = 1, KEYBOARD = 2;
/** 窗口至少留这么多在画布里，不然就拖不回来了。 */
const VISIBLE = 48;
const MAXIMIZED = 1, FULLSCREEN = 2, RESIZING = 3, ACTIVATED = 4;
// 锚点和缩放边缘都用编号表示方向
const TOP = new Set([1, 5, 7]), BOTTOM = new Set([2, 6, 8]), LEFT = new Set([3, 5, 6]), RIGHT = new Set([4, 7, 8]);

type Size = [width: number, height: number];
type Damage = [scaled: boolean, ...Rect];
/** 可以点击的范围，依次加上或去掉一块。 */
type Region = [add: boolean, ...Rect][];

/** 下次提交时才生效的内容；`undefined` 表示没有变化。 */
interface Pending {
  buffer?: Resource<"wl_buffer"> | null;
  damage: Damage[];
  frames: Resource<"wl_callback">[];
  scale?: number;
  input?: Region | null;
}

interface SurfaceState {
  pending: Pending;
  scale: number;
  input?: Region | null;
  buffer: Resource<"wl_buffer"> | null;
  texture: Texture | null;
  window?: AppWindow;
  // 子 surface，从下到上；位置相对父 surface
  parent?: Surface | null;
  below: Surface[];
  above: Surface[];
  x: number;
  y: number;
}
export type Surface = Resource<"wl_surface">;

/** 程序的窗口或弹出菜单。 */
export interface AppWindow {
  surface: Surface;
  xdg: Resource<"xdg_surface">;
  toplevel?: Resource<"xdg_toplevel">;
  popup?: Resource<"xdg_popup">;
  /** 弹出菜单从哪个窗口打开 */
  parent?: AppWindow;
  /** 对话框属于哪个窗口 */
  owner?: AppWindow;
  title?: string;
  /** 位置和大小都不含阴影，`geometry` 是不含阴影的范围 */
  x: number;
  y: number;
  size: Size;
  geometry?: Rect;
  mapped: boolean;
  configured: boolean;
  acked: number;
  /** 最大化或全屏，都不是时为 0 */
  fills: number;
  restore: Rect | null;
  /** 程序确认了这次大小后居中 */
  centerAfter?: number;
  /** 正在拖动的边缘，以及不动的右下角 */
  edge: number;
  fixed: Size;
}

interface Pool {
  client: Client;
  file: File;
  users: number;
}

interface Positioner {
  size: Size;
  rect: Rect;
  offset: Size;
  anchor: number;
  gravity: number;
}

declare module "./wayland.ts" {
  interface State {
    wl_surface: SurfaceState;
    wl_subsurface: { surface: Surface };
    wl_region: { rects: Region };
    wl_shm_pool: Pool;
    wl_buffer: Picture & { pool: Pool };
    zwp_linux_buffer_params_v1: { file: File; offset: number; stride: number };
    xdg_positioner: Positioner;
    xdg_surface: { window: AppWindow };
    xdg_toplevel: { window: AppWindow };
    xdg_popup: { window: AppWindow };
  }
}

export interface Options {
  /** 远端是整个桌面，让它铺满网页 */
  desktop?: boolean;
  /** 远端不会按屏幕缩放，窗口坐标就用屏幕的真实像素 */
  unscaled?: boolean;
}

export class Compositor {
  renderer: Renderer;
  desktop: boolean;
  unscaled: boolean;
  keymap: Uint8Array;
  clients = new Set<Client>();
  windows: AppWindow[] = []; // 从下到上
  popups: AppWindow[] = [];
  active: AppWindow | null = null;
  cursor: { surface: Surface | null; x: number; y: number } | null = null;
  serial = 0;
  scheduled = false;
  frames: Resource<"wl_callback">[] = [];
  handlers: Handlers;

  /** 光标换了图片；`null` 表示隐藏，`undefined` 表示恢复默认 */
  onCursor: (image?: ImageData | null, scale?: number, x?: number, y?: number) => void = () => {};
  onTitle: (title: string) => void = () => {};
  onDraw = () => {};
  onLayout = () => {};
  onActivate: (surface: Surface | null) => void = () => {};
  onDestroy: (surface: Surface) => void = () => {};
  onDisconnect: (client: Client) => void = () => {};
  onGrab: (window: AppWindow, edge: number) => void = () => {};
  onDevice: (device: Resource<"wl_pointer"> | Resource<"wl_keyboard">) => void = () => {};

  constructor(renderer: Renderer, keymap: string, { desktop = false, unscaled = false }: Options = {}) {
    this.renderer = renderer;
    this.desktop = desktop;
    this.unscaled = unscaled;
    this.keymap = new TextEncoder().encode(keymap + "\0");
    renderer.onRestore = () => this.reupload();
    this.handlers = this.createHandlers();
  }

  addClient(waypipe: Client["waypipe"]) {
    const client = new Client(waypipe, this.handlers);
    this.clients.add(client);
    return client;
  }

  removeClient(client: Client) {
    this.clients.delete(client);
    for (const surface of client.all("wl_surface")) this.destroySurface(surface);
    client.objects.clear();
    this.onDisconnect(client);
  }

  nextSerial() {
    return ++this.serial;
  }

  /** 一个 CSS 像素对应屏幕上几个像素，画布大小改变时更新。 */
  private pixelRatio = currentPixelRatio();

  get size(): Size {
    const { canvas } = this.renderer;
    return [Math.round(canvas.clientWidth * this.density), Math.round(canvas.clientHeight * this.density)];
  }

  /** 一个 CSS 像素对应几个窗口坐标。 */
  get density() {
    return this.unscaled ? this.pixelRatio : 1;
  }

  resize() {
    const { canvas } = this.renderer;
    this.pixelRatio = currentPixelRatio();
    canvas.width = Math.round(canvas.clientWidth * this.pixelRatio);
    canvas.height = Math.round(canvas.clientHeight * this.pixelRatio);
    for (const client of this.clients) client.all("wl_output").forEach((output) => this.describeOutput(output));
    for (const window of this.windows) {
      if (window.fills) this.configure(window, ...this.size);
      else this.moveTo(window, window.x, window.y);
    }
    this.schedule();
  }

  describeOutput(output: Resource<"wl_output">) {
    const scale = this.unscaled ? 1 : Math.ceil(this.pixelRatio);
    const [width, height] = this.size.map((value) => value * scale);
    output.send("geometry", 0, 0, 300, 200, 0, "maypipe", "web", 0);
    output.send("mode", 1, width, height, 60000);
    if (output.version < 2) return;
    output.send("scale", scale);
    output.send("done");
  }

  // ---- 绘制 ----

  schedule() {
    if (this.scheduled) return;
    this.scheduled = true;
    requestAnimationFrame((time) => {
      this.scheduled = false;
      this.onLayout();
      this.renderer.draw(this.layers(), ...this.size);
      this.onDraw();
      for (const callback of this.frames.splice(0)) callback.send("done", time);
    });
  }

  /** 要画的所有 surface，从下到上。 */
  layers() {
    const layers: (Layer & { surface: Surface })[] = [];
    const visit = (surface: Surface, x: number, y: number) => {
      for (const child of surface.below) visit(child, x + child.x, y + child.y);
      if (surface.texture) {
        const [w, h] = sizeOf(surface);
        layers.push({ surface, texture: surface.texture, x, y, w, h });
      }
      for (const child of surface.above) visit(child, x + child.x, y + child.y);
    };
    for (const window of [...this.windows, ...this.popups]) {
      const [x, y] = this.originOf(window);
      visit(window.surface, x, y);
    }
    return layers;
  }

  /** 窗口的位置不含阴影，这里换算成 surface 左上角在画布上的位置。 */
  originOf(window: AppWindow): [x: number, y: number] {
    const [left, top] = window.geometry ?? [0, 0];
    if (!window.parent) return [window.x - left, window.y - top];
    const parent = window.parent;
    const [x, y] = this.originOf(parent);
    const [parentLeft, parentTop] = parent.geometry ?? [0, 0];
    return [x + parentLeft + window.x - left, y + parentTop + window.y - top];
  }

  /** 画布上某一点的 surface，以及这点在它上面的坐标。 */
  surfaceAt(px: number, py: number) {
    return this.layers()
      .reverse()
      .map(({ surface, x, y, w, h }) => ({ surface, x: px - x, y: py - y, w, h }))
      .find(({ surface, x, y, w, h }) => x >= 0 && y >= 0 && x < w && y < h && acceptsInput(surface, x, y));
  }

  // ---- surface ----

  commit(surface: Surface) {
    const { pending } = surface;
    surface.pending = emptyState();
    if (pending.scale) surface.scale = pending.scale;
    if (pending.input !== undefined) surface.input = pending.input;
    if (pending.buffer !== undefined) {
      this.applyBuffer(surface, pending);
      if (surface === this.cursor?.surface) this.showCursor();
    }
    this.frames.push(...pending.frames);

    const window = surface.window;
    if (window && !window.mapped) {
      if (surface.texture) this.map(window);
      else if (!window.configured) {
        if (this.desktop && window.toplevel) window.fills = FULLSCREEN;
        this.configure(window, ...(window.fills ? this.size : window.size));
      }
    } else if (window && !surface.texture) {
      this.unmap(window);
    } else if (window) {
      this.keepEdge(window);
      if (window.centerAfter !== undefined && window.centerAfter <= window.acked) this.center(window);
    }
    this.schedule();
  }

  applyBuffer(surface: Surface, { buffer = null, damage }: Pending) {
    surface.buffer = buffer;
    if (!buffer) {
      this.renderer.remove(surface.texture);
      surface.texture = null;
      return;
    }
    const rects = damage.map(([scaled, ...rect]) => (scaled ? (rect.map((value) => value * surface.scale) as Rect) : rect));
    surface.texture = this.renderer.upload(surface.texture, buffer, rects);
    buffer.send("release"); // 内容已经复制到贴图里了
  }

  /** 显卡重置后贴图全部丢失，用各个 surface 最近一次的内容重新上传。 */
  reupload() {
    for (const client of this.clients) {
      for (const surface of client.all("wl_surface")) {
        if (surface.texture) surface.texture = this.renderer.upload(null, surface.buffer!, []);
      }
    }
    this.schedule();
  }

  destroySurface(surface: Surface) {
    if (surface === this.cursor?.surface) this.cursor = null;
    if (surface.window) this.unmap(surface.window);
    detach(surface);
    this.renderer.remove(surface.texture);
    surface.texture = surface.buffer = null;
    this.frames = this.frames.filter((callback) => callback.alive);
    this.onDestroy(surface);
    this.schedule();
  }

  showCursor() {
    const { surface, x = 0, y = 0 } = this.cursor ?? {};
    if (!surface?.texture) return this.onCursor(null);
    const { texture, scale } = surface;
    const pixels = this.renderer.read(texture);
    const image = new ImageData(texture.width, texture.height);
    for (let at = 0; at < pixels.length; at += 4) {
      const alpha = texture.opaque ? 255 : pixels[at + 3];
      for (let i = 0; i < 3; i++) image.data[at + i] = alpha && (pixels[at + 2 - i] * 255) / alpha;
      image.data[at + 3] = alpha;
    }
    this.onCursor(image, scale * this.density, x / this.density, y / this.density);
  }

  // ---- 窗口 ----

  map(window: AppWindow) {
    window.mapped = true;
    if (window.popup) return this.popups.push(window);
    if (window.fills) [window.x, window.y] = [0, 0];
    else this.center(window);
    this.windows.push(window);
    this.activate(window);
  }

  /** 对话框放在所属窗口中间，其他窗口放在画布中间并依次错开。 */
  center(window: AppWindow) {
    window.centerAfter = undefined;
    const { owner } = window;
    const [w, h] = extentOf(window);
    const [left, top, width, height] = owner?.mapped ? [owner.x, owner.y, ...extentOf(owner)] : [0, 0, ...this.size];
    const others = this.windows.filter((other) => other !== window).length;
    const step = owner?.mapped ? 0 : (others % 6) * 28;
    const [x, y] = [left + (width - w) / 2 + step, top + (height - h) / 2 + step];
    this.moveTo(window, Math.max(0, Math.round(x)), Math.max(0, Math.round(y)));
  }

  /** 移动窗口，但总留一部分在画布里。 */
  moveTo(window: AppWindow, x: number, y: number) {
    const [width, height] = this.size;
    window.x = Math.max(VISIBLE - extentOf(window)[0], Math.min(x, width - VISIBLE));
    window.y = Math.max(0, Math.min(y, height - VISIBLE));
    this.schedule();
  }

  unmap(window: AppWindow) {
    if (!window.mapped) return;
    window.mapped = window.configured = false;
    if (window.toplevel) Object.assign(window, { size: [0, 0], fills: 0, restore: null });
    this.popups = this.popups.filter((popup) => popup !== window);
    this.windows = this.windows.filter((other) => other !== window);
    if (this.active === window) this.activate(window.owner?.mapped ? window.owner : (this.windows.at(-1) ?? null));
  }

  /** 移到最上面，它的对话框仍在它上面。 */
  raise(window: AppWindow) {
    const family = new Set([window]);
    for (const member of family) for (const other of this.windows) if (other.owner === member) family.add(other);
    this.windows = [...this.windows.filter((other) => !family.has(other)), ...family];
    this.schedule();
  }

  activate(window: AppWindow | null) {
    if (window) this.raise(window);
    if (this.active === window) return;
    const previous = this.active;
    this.active = window;
    for (const changed of [previous, window]) if (changed?.mapped) this.configure(changed, ...changed.size);
    this.onActivate(window?.surface ?? null);
    this.onTitle(window?.title ?? "");
    this.schedule();
  }

  configure(window: AppWindow, width: number, height: number, ...states: number[]) {
    window.configured = true;
    window.size = [width, height];
    if (window.popup) {
      window.popup.send("configure", window.x, window.y, width, height);
    } else {
      if (window.fills) states.push(window.fills);
      if (window === this.active) states.push(ACTIVATED);
      window.toplevel!.send("configure", width, height, new Uint8Array(new Uint32Array(states).buffer));
    }
    window.xdg.send("configure", this.nextSerial());
    return this.serial;
  }

  /** 最大化、全屏和还原。 */
  fill(window: AppWindow, state: number) {
    const filled = window.fills;
    window.edge = 0;
    window.fills = state;
    window.centerAfter = undefined;
    if (!window.configured) return; // 首次提交时一起告诉程序
    if (state) {
      if (!filled && window.mapped) window.restore = [window.x, window.y, ...extentOf(window)];
      [window.x, window.y] = [0, 0];
      this.configure(window, ...this.size);
    } else if (!filled) {
      this.configure(window, ...window.size);
    } else if (window.restore) {
      const [x, y, ...size] = window.restore;
      window.restore = null;
      this.configure(window, ...size);
      this.moveTo(window, x, y);
    } else {
      // 一打开就占满，没有原来的大小：由程序决定，画出来后再居中
      window.centerAfter = this.configure(window, 0, 0);
    }
  }

  /** 拖动边缘缩放。拖的是左边或上边时，等新画面到了再移动，对边才不会跳。 */
  resizeTo(window: AppWindow, edge: number, width: number, height: number) {
    window.edge = edge;
    this.configure(window, Math.max(width, 80), Math.max(height, 60), RESIZING);
  }

  keepEdge(window: AppWindow) {
    if (!window.edge) return;
    const [w, h] = extentOf(window);
    if (LEFT_EDGES.has(window.edge)) window.x = window.fixed[0] - w;
    if (TOP_EDGES.has(window.edge)) window.y = window.fixed[1] - h;
  }

  finishResize(window: AppWindow) {
    if (window.mapped) this.configure(window, ...window.size);
  }

  closePopups() {
    for (const popup of this.popups.splice(0).reverse()) {
      popup.mapped = false;
      popup.popup!.send("popup_done");
    }
    this.schedule();
  }

  // ---- 协议 ----

  createHandlers(): Handlers {
    const compositor = this;
    return {
      wl_display: {
        sync: (display, callback) => callback.send("done", compositor.serial),
        get_registry: (display, registry) =>
          GLOBALS.forEach(([name, version], index) => registry.send("global", index + 1, name, version)),
      },
      wl_registry: {
        bind({ client }, index, name, version, id) {
          if (name === "wl_shm") {
            const shm = client.add(id, name, version);
            for (const format of [ARGB8888, XRGB8888]) shm.send("format", format);
          } else if (name === "wl_seat") {
            const seat = client.add(id, name, version);
            seat.send("capabilities", POINTER | KEYBOARD);
            if (version >= 2) seat.send("name", "web");
          } else if (name === "wl_output") {
            compositor.describeOutput(client.add(id, name, version));
          } else {
            const global = GLOBALS.find((global) => global[0] === name);
            if (global) client.add(id, global[0], version);
          }
        },
      },
      wl_compositor: {
        create_surface(_, surface) {
          const state: SurfaceState = { pending: emptyState(), scale: 1, buffer: null, texture: null, below: [], above: [], x: 0, y: 0 };
          Object.assign(surface, state);
          surface.client.all("wl_output").forEach((output) => surface.send("enter", output));
        },
        create_region: (_, region) => (region.rects = []),
      },
      wl_region: {
        add: (region, ...rect) => region.rects.push([true, ...rect]),
        subtract: (region, ...rect) => region.rects.push([false, ...rect]),
      },
      wl_surface: {
        destroy: (surface) => compositor.destroySurface(surface),
        attach: (surface, buffer) => (surface.pending.buffer = buffer),
        damage: (surface, ...rect) => surface.pending.damage.push([true, ...rect]),
        damage_buffer: (surface, ...rect) => surface.pending.damage.push([false, ...rect]),
        frame: (surface, callback) => surface.pending.frames.push(callback),
        set_opaque_region() {},
        set_input_region: (surface, region) => (surface.pending.input = region && [...region.rects]),
        set_buffer_scale: (surface, scale) => (surface.pending.scale = scale),
        commit: (surface) => compositor.commit(surface),
      },
      wl_subcompositor: {
        get_subsurface(_, subsurface, surface, parent) {
          Object.assign(surface, { parent, x: 0, y: 0 });
          parent.above.push(surface);
          subsurface.surface = surface;
        },
      },
      wl_subsurface: {
        destroy: ({ surface }) => detach(surface),
        set_position: ({ surface }, x, y) => Object.assign(surface, { x, y }),
        place_above: ({ surface }, sibling) => restack(surface, sibling, 1),
        place_below: ({ surface }, sibling) => restack(surface, sibling, 0),
        set_sync() {},
        set_desync() {},
      },
      wl_shm: {
        create_pool: (_, pool, file) => Object.assign(pool, { file, users: 1 }),
      },
      wl_shm_pool: {
        create_buffer(pool, buffer, offset, width, height, stride, format) {
          Object.assign(buffer, { pool, offset, width, height, stride, opaque: format === XRGB8888 });
          pool.users++;
        },
        resize() {}, // 文件变大由 waypipe 通知
        destroy: releasePool,
      },
      zwp_linux_dmabuf_v1: {
        get_default_feedback: (_, feedback) => describeFormats(feedback),
        get_surface_feedback: (_, feedback) => describeFormats(feedback),
      },
      zwp_linux_buffer_params_v1: {
        add: (params, file, plane, offset, stride) => Object.assign(params, { file, offset, stride }),
        create(params, width, height, format) {
          const buffer = params.client.create("wl_buffer", 1);
          fillBuffer(buffer, params, width, height, format);
          params.send("created", buffer.id);
        },
        create_immed: (params, buffer, width, height, format) => fillBuffer(buffer, params, width, height, format),
      },
      wl_buffer: { destroy: ({ pool }) => releasePool(pool) },
      wl_seat: {
        get_pointer: (_, pointer) => compositor.onDevice(pointer),
        get_keyboard(_, keyboard) {
          keyboard.send("keymap", 1, compositor.keymap, compositor.keymap.length);
          if (keyboard.version >= 4) keyboard.send("repeat_info", 25, 400);
          compositor.onDevice(keyboard);
        },
      },
      wl_pointer: {
        set_cursor(pointer, serial, surface, x, y) {
          compositor.cursor = { surface, x, y };
          compositor.showCursor();
        },
      },
      xdg_wm_base: {
        create_positioner: (_, positioner) => Object.assign(positioner, { size: [0, 0], rect: [0, 0, 0, 0], offset: [0, 0], anchor: 0, gravity: 0 }),
        get_xdg_surface(_, xdg, surface: Surface) {
          xdg.window = surface.window = {
            ...{ xdg, surface, x: 0, y: 0, size: [0, 0], fixed: [0, 0] },
            ...{ mapped: false, configured: false, acked: 0, fills: 0, edge: 0, restore: null },
          };
        },
        pong() {},
      },
      xdg_positioner: {
        set_size: (positioner, ...size) => Object.assign(positioner, { size }),
        set_anchor_rect: (positioner, ...rect) => Object.assign(positioner, { rect }),
        set_anchor: (positioner, anchor) => Object.assign(positioner, { anchor }),
        set_gravity: (positioner, gravity) => Object.assign(positioner, { gravity }),
        set_offset: (positioner, ...offset) => Object.assign(positioner, { offset }),
        set_constraint_adjustment() {},
        set_reactive() {},
        set_parent_size() {},
        set_parent_configure() {},
      },
      xdg_surface: {
        get_toplevel: (xdg, toplevel) => (toplevel.window = Object.assign(xdg.window, { toplevel })),
        get_popup(xdg, popup, parent, positioner) {
          const window = (popup.window = Object.assign(xdg.window, { popup, parent: parent?.window, size: positioner.size }));
          [window.x, window.y] = compositor.place(positioner, window);
        },
        set_window_geometry: (xdg, ...geometry) => (xdg.window.geometry = geometry),
        ack_configure: ({ window }, serial) => (window.acked = serial),
      },
      xdg_toplevel: {
        destroy: ({ window }) => compositor.unmap(window),
        set_parent: ({ window }, parent) => (window.owner = parent?.window),
        set_title({ window }, title) {
          window.title = title;
          if (window === compositor.active) compositor.onTitle(title);
        },
        move: ({ window }) => compositor.onGrab(window, 0),
        resize: ({ window }, seat, serial, edge) => compositor.onGrab(window, edge),
        set_maximized: ({ window }) => compositor.fill(window, MAXIMIZED),
        unset_maximized: ({ window }) => compositor.fill(window, 0),
        set_fullscreen: ({ window }) => compositor.fill(window, FULLSCREEN),
        unset_fullscreen: ({ window }) => compositor.fill(window, 0),
      },
      xdg_popup: {
        destroy: ({ window }) => compositor.unmap(window),
        grab() {},
        reposition(popup, positioner: Positioner, token) {
          const { window } = popup;
          window.size = positioner.size;
          [window.x, window.y] = compositor.place(positioner, window);
          popup.send("repositioned", token);
          compositor.configure(window, ...window.size);
        },
      },
    };
  }

  /** 弹出菜单相对父窗口的位置，超出画布就移回来。 */
  place({ rect, anchor, gravity, offset, size }: Positioner, { parent }: AppWindow): [x: number, y: number] {
    const along = (set1: Set<number>, set2: Set<number>, value: number) => (set1.has(value) ? -1 : set2.has(value) ? 1 : 0);
    const axis = (index: 0 | 1, before: Set<number>, after: Set<number>) => {
      const edge = rect[index] + (rect[index + 2] * (1 + along(before, after, anchor))) / 2;
      return edge + (size[index] * (along(before, after, gravity) - 1)) / 2 + offset[index];
    };
    const at = [axis(0, LEFT, RIGHT), axis(1, TOP, BOTTOM)];
    if (parent) {
      const origin = this.originOf(parent);
      for (const i of [0, 1]) {
        const start = origin[i] + (parent.geometry?.[i] ?? 0);
        at[i] = Math.max(-start, Math.min(at[i], this.size[i] - size[i] - start));
      }
    }
    return [Math.round(at[0]), Math.round(at[1])];
  }
}

const LEFT_EDGES = new Set([4, 5, 6]), TOP_EDGES = new Set([1, 5, 9]);

function describeFormats(feedback: Resource<"zwp_linux_dmabuf_feedback_v1">) {
  const table = new BigUint64Array(DMABUF_FORMATS.flatMap((format) => [BigInt(format), 0n]));
  const indices = new Uint16Array(DMABUF_FORMATS.map((_, index) => index));
  feedback.send("format_table", new Uint8Array(table.buffer), table.byteLength);
  feedback.send("main_device", DMABUF_DEVICE);
  feedback.send("tranche_target_device", DMABUF_DEVICE);
  feedback.send("tranche_flags", 0);
  feedback.send("tranche_formats", new Uint8Array(indices.buffer));
  feedback.send("tranche_done");
  feedback.send("done");
}

function fillBuffer(
  buffer: Resource<"wl_buffer">,
  { client, file, offset, stride }: Resource<"zwp_linux_buffer_params_v1">,
  width: number,
  height: number,
  format: number,
) {
  const pool = { client, file, users: 1 };
  Object.assign(buffer, { pool, offset, width, height, stride, opaque: format === DMABUF_FORMATS[1] });
}

function emptyState(): Pending {
  return { damage: [], frames: [] };
}

/** 手机把网页缩小显示，只看 devicePixelRatio 会画出几倍于屏幕的像素，内存不够用。 */
function currentPixelRatio() {
  return devicePixelRatio * Math.min(1, globalThis.visualViewport?.scale ?? 1);
}

export function sizeOf({ texture, scale }: Surface): Size {
  return texture ? [texture.width / scale, texture.height / scale] : [0, 0];
}

/** 窗口的宽和高，不含阴影。 */
export function extentOf({ geometry, surface }: AppWindow): Size {
  return geometry ? [geometry[2], geometry[3]] : sizeOf(surface);
}

function acceptsInput(surface: Surface, x: number, y: number) {
  if (!surface.input) return true;
  return surface.input.reduce(
    (inside, [add, left, top, w, h]) => (x >= left && y >= top && x < left + w && y < top + h ? add : inside),
    false,
  );
}

function detach(surface: Surface) {
  const { parent } = surface;
  if (!parent) return;
  for (const list of [parent.below, parent.above]) if (list.includes(surface)) list.splice(list.indexOf(surface), 1);
  surface.parent = null;
}

/** 把子 surface 放到 `sibling` 的上面（`after` 为 1）或下面；`sibling` 也可以是父 surface。 */
function restack(surface: Surface, sibling: Surface, after: 0 | 1) {
  const parent = surface.parent!;
  detach(surface);
  surface.parent = parent;
  if (sibling === parent) return after ? parent.above.unshift(surface) : parent.below.push(surface);
  const list = parent.below.includes(sibling) ? parent.below : parent.above;
  list.splice(list.indexOf(sibling) + after, 0, surface);
}

function releasePool(pool: Pool) {
  if (--pool.users === 0) pool.client.waypipe.forget(pool.file);
}
