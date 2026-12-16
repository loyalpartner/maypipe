// The Wayland server: surfaces, windows, popups and input devices. All programs' windows share one
// canvas.
import type { Layer, Rect, Renderer } from "./renderer.ts";
import { Painting } from "./painting.ts";
import { Client, type Handlers, type Resource } from "./wayland.ts";
import type { Update } from "./waypipe.ts";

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
// Formats for GPU buffers. The remote waypipe picks a layout its own GPU supports, so only the
// color format matters here.
const DMABUF_FORMATS = ["AR24", "XR24"].map((name) => new DataView(new TextEncoder().encode(name).buffer).getUint32(0, true));
const DMABUF_DEVICE = new Uint8Array(new BigUint64Array([0xe280n]).buffer);
const POINTER = 1, KEYBOARD = 2;
// Messages for the forwarder, see `Control` in src/screen.rs
const SHOWN = 1, REFRESH = 3, BUFFER = 4;
const MAX_VIDEO_FAILURES = 3;
export const PLAYS_VIDEO = 2;
/** Keep at least this much of a window inside the canvas, or it could not be dragged back. */
const VISIBLE = 48;
const MAXIMIZED = 1, FULLSCREEN = 2, RESIZING = 3, ACTIVATED = 4;
// Anchors and resize edges both encode directions as numbers
const TOP = new Set([1, 5, 7]), BOTTOM = new Set([2, 6, 8]), LEFT = new Set([3, 5, 6]), RIGHT = new Set([4, 7, 8]);

type Size = [width: number, height: number];
/** The clickable area: rectangles added or removed in order. */
type Region = [add: boolean, ...Rect][];

/** State that takes effect on the next commit; `undefined` means unchanged. */
interface Pending {
  buffer?: Resource<"wl_buffer"> | null;
  frames: Resource<"wl_callback">[];
  scale?: number;
  input?: Region | null;
}

interface SurfaceState {
  pending: Pending;
  scale: number;
  input?: Region | null;
  painting: Painting;
  window?: AppWindow;
  // Subsurfaces from bottom to top, positioned relative to the parent surface
  parent?: Surface | null;
  below: Surface[];
  above: Surface[];
  x: number;
  y: number;
}
export type Surface = Resource<"wl_surface">;

/** A program's window or popup. */
export interface AppWindow {
  surface: Surface;
  xdg: Resource<"xdg_surface">;
  toplevel?: Resource<"xdg_toplevel">;
  popup?: Resource<"xdg_popup">;
  /** The window a popup was opened from */
  parent?: AppWindow;
  /** The window a dialog belongs to */
  owner?: AppWindow;
  title?: string;
  /** Position and size exclude the shadow; `geometry` is the area without it */
  x: number;
  y: number;
  size: Size;
  geometry?: Rect;
  mapped: boolean;
  configured: boolean;
  acked: number;
  /** Maximized or fullscreen; 0 if neither */
  fills: number;
  restore: Rect | null;
  /** Center once the program has acknowledged this size */
  centerAfter?: number;
  /** The edges being dragged, and the bottom-right corner that stays put */
  edge: number;
  fixed: Size;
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
    xdg_positioner: Positioner;
    xdg_surface: { window: AppWindow };
    xdg_toplevel: { window: AppWindow };
    xdg_popup: { window: AppWindow };
  }
}

export interface Options {
  /** The remote side is a whole desktop, so let it fill the page */
  desktop?: boolean;
  /** The remote side does not scale, so window coordinates are real screen pixels */
  unscaled?: boolean;
  /** Main windows fill the page, as on phones and tablets */
  fillPage?: boolean;
}

export class Compositor {
  renderer: Renderer;
  desktop: boolean;
  fillPage: boolean;
  unscaled: boolean;
  keymap: Uint8Array;
  clients = new Set<Client>();
  windows: AppWindow[] = []; // from bottom to top
  popups: AppWindow[] = [];
  active: AppWindow | null = null;
  cursor: { surface: Surface | null; x: number; y: number } | null = null;
  serial = 0;
  scheduled = false;
  frames: Resource<"wl_callback">[] = [];
  handlers: Handlers;

  /** The cursor image changed; `null` hides it, `undefined` restores the default */
  onCursor: (image?: ImageData | null, scale?: number, x?: number, y?: number) => void = () => {};
  onTitle: (title: string) => void = () => {};
  /** New content has been drawn into the textures */
  onPaint = () => {};
  onDraw = () => {};
  onLayout = () => {};
  onActivate: (surface: Surface | null) => void = () => {};
  onDestroy: (surface: Surface) => void = () => {};
  onDisconnect: (client: Client) => void = () => {};
  onGrab: (window: AppWindow, edge: number) => void = () => {};
  onDevice: (device: Resource<"wl_pointer"> | Resource<"wl_keyboard">) => void = () => {};

  constructor(renderer: Renderer, keymap: string, { desktop = false, unscaled = false, fillPage = false }: Options = {}) {
    this.renderer = renderer;
    this.desktop = desktop;
    this.fillPage = fillPage;
    this.unscaled = unscaled;
    this.keymap = new TextEncoder().encode(keymap + "\0");
    renderer.onRestore = () => this.restore();
    this.handlers = this.createHandlers();
  }

  addClient(waypipe: Client["waypipe"], control: Client["control"]) {
    const client = new Client(waypipe, control, this.handlers);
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

  /** Screen pixels per CSS pixel, updated when the canvas changes size. */
  private pixelRatio = currentPixelRatio();

  get size(): Size {
    const { canvas } = this.renderer;
    return [Math.round(canvas.clientWidth * this.density), Math.round(canvas.clientHeight * this.density)];
  }

  /** Window coordinates per CSS pixel. */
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

  // ---- Drawing ----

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

  /** All surfaces to draw, from bottom to top. */
  layers() {
    const layers: (Layer & { surface: Surface })[] = [];
    const visit = (surface: Surface, x: number, y: number) => {
      for (const child of surface.below) visit(child, x + child.x, y + child.y);
      if (surface.painting.texture) {
        const [w, h] = sizeOf(surface);
        layers.push({ surface, texture: surface.painting.texture, x, y, w, h });
      }
      for (const child of surface.above) visit(child, x + child.x, y + child.y);
    };
    for (const window of [...this.windows, ...this.popups]) {
      const [x, y] = this.originOf(window);
      visit(window.surface, x, y);
    }
    return layers;
  }

  /**
   * A window's position excludes its shadow; convert it to where the surface's top-left corner is
   * on the canvas.
   */
  originOf(window: AppWindow): [x: number, y: number] {
    const [left, top] = window.geometry ?? [0, 0];
    if (!window.parent) return [window.x - left, window.y - top];
    const parent = window.parent;
    const [x, y] = this.originOf(parent);
    const [parentLeft, parentTop] = parent.geometry ?? [0, 0];
    return [x + parentLeft + window.x - left, y + parentTop + window.y - top];
  }

  /** The surface at a point on the canvas, and that point in its coordinates. */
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
      if (!pending.buffer) surface.painting.clear();
      pending.buffer?.send("release"); // the server has already copied the content
      if (surface === this.cursor?.surface) this.showCursor();
    }
    this.frames.push(...pending.frames);

    const window = surface.window;
    if (window && !window.mapped) {
      if (surface.painting.texture) this.map(window);
      else if (!window.configured) {
        if (this.desktop && window.toplevel) window.fills = FULLSCREEN;
        else if (this.fillPage && window.toplevel && !window.owner && !window.fills) window.fills = MAXIMIZED;
        this.configure(window, ...(window.fills ? this.size : window.size));
      }
    } else if (window && !surface.painting.texture) {
      this.unmap(window);
    } else if (window) {
      this.keepEdge(window);
      // it was centered while it was smaller
      if (window.fills && extentOf(window).every((extent, i) => extent >= this.size[i])) [window.x, window.y] = [0, 0];
      if (window.centerAfter !== undefined && window.centerAfter <= window.acked) this.center(window);
    }
    this.schedule();
  }

  /**
   * The picture changed. This does not wait for a Wayland commit; only a size change is followed
   * directly by one.
   */
  update(client: Client, update: Update) {
    const surface = client.objects.get(update.surface);
    if (surface?.type !== "wl_surface") return client.control(SHOWN);
    (surface as unknown as Surface).painting.receive(update);
  }

  createPainting(surface: Surface) {
    const { client } = surface;
    let failures = 0;
    return new Painting(this.renderer, {
      shown: () => client.control(SHOWN),
      changed: () => {
        if (surface === this.cursor?.surface) this.showCursor();
        this.onPaint();
        this.schedule();
      },
      videoFailed(error) {
        console.warn("video decoding failed", error);
        // An occasional failure is normal, for example when the browser reclaims a background tab's
        // decoder. Just start again.
        if (++failures === MAX_VIDEO_FAILURES) client.control(PLAYS_VIDEO, 0);
        client.control(REFRESH);
      },
    });
  }

  /** A GPU reset loses all textures, so ask the server to send them again. */
  restore() {
    for (const client of this.clients) {
      for (const surface of client.all("wl_surface")) {
        if (surface.painting.texture) surface.painting.restore();
      }
      client.control(REFRESH);
    }
    this.schedule();
  }

  destroySurface(surface: Surface) {
    if (surface === this.cursor?.surface) this.cursor = null;
    if (surface.window) this.unmap(surface.window);
    detach(surface);
    surface.painting.clear();
    this.frames = this.frames.filter((callback) => callback.alive);
    this.onDestroy(surface);
    this.schedule();
  }

  showCursor() {
    const { surface, x = 0, y = 0 } = this.cursor ?? {};
    const texture = surface?.painting.texture;
    if (!texture) return this.onCursor(null);
    const { scale } = surface;
    const pixels = this.renderer.read(texture);
    const image = new ImageData(texture.width, texture.height);
    for (let at = 0; at < pixels.length; at += 4) {
      const alpha = texture.opaque ? 255 : pixels[at + 3];
      for (let i = 0; i < 3; i++) image.data[at + i] = alpha && (pixels[at + 2 - i] * 255) / alpha;
      image.data[at + 3] = alpha;
    }
    this.onCursor(image, scale * this.density, x / this.density, y / this.density);
  }

  // ---- Windows ----

  map(window: AppWindow) {
    window.mapped = true;
    if (window.popup) return this.popups.push(window);
    const [width, height] = extentOf(window);
    // Some windows keep their own size, such as a login window, even when asked to fill the page.
    const smaller = width < this.size[0] && height < this.size[1];
    if (window.fills && !(this.fillPage && smaller)) [window.x, window.y] = [0, 0];
    else this.center(window);
    this.windows.push(window);
    this.activate(window);
  }

  /** Centers dialogs on their window and other windows on the canvas, each slightly offset. */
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

  /** Moves a window, always keeping part of it inside the canvas. */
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

  /** Raises a window, keeping its dialogs above it. */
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

  /** Maximize, fullscreen and restore. */
  fill(window: AppWindow, state: number) {
    const filled = window.fills;
    window.edge = 0;
    window.fills = state;
    window.centerAfter = undefined;
    if (!window.configured) return; // sent to the program with its first commit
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
      // It opened maximized and has no earlier size: let the program choose, then center it once
      // drawn
      window.centerAfter = this.configure(window, 0, 0);
    }
  }

  /**
   * Resizes by dragging an edge. For the left and top edges, wait for the new picture before
   * moving, so that the opposite edge does not jump.
   */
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

  // ---- Protocols ----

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
          const painting = compositor.createPainting(surface);
          const state: SurfaceState = { pending: emptyState(), scale: 1, painting, below: [], above: [], x: 0, y: 0 };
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
        damage() {}, // the server works out what changed
        damage_buffer() {},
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
      zwp_linux_dmabuf_v1: {
        get_default_feedback: (_, feedback) => describeFormats(feedback),
        get_surface_feedback: (_, feedback) => describeFormats(feedback),
      },
      zwp_linux_buffer_params_v1: {
        create(params) {
          const buffer = params.client.create("wl_buffer", 1);
          params.client.control(BUFFER, params.id, buffer.id);
          params.send("created", buffer.id);
        },
      },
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

  /** The popup's position relative to its parent, moved back if it leaves the canvas. */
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

function emptyState(): Pending {
  return { frames: [] };
}

/**
 * Phones shrink the page. Going by devicePixelRatio alone would draw several times more pixels than
 * the screen has and run out of memory.
 */
function currentPixelRatio() {
  return devicePixelRatio * Math.min(1, globalThis.visualViewport?.scale ?? 1);
}

export function sizeOf({ painting: { texture }, scale }: Surface): Size {
  return texture ? [texture.width / scale, texture.height / scale] : [0, 0];
}

/** The window's width and height, without the shadow. */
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

/**
 * Places a subsurface above (`after` is 1) or below `sibling`, which may also be the parent
 * surface.
 */
function restack(surface: Surface, sibling: Surface, after: 0 | 1) {
  const parent = surface.parent!;
  detach(surface);
  surface.parent = parent;
  if (sibling === parent) return after ? parent.above.unshift(surface) : parent.below.push(surface);
  const list = parent.below.includes(sibling) ? parent.below : parent.above;
  list.splice(list.indexOf(sibling) + after, 0, surface);
}
