// 把网页的鼠标和键盘事件交给 Wayland 程序。
import { extentOf, type AppWindow, type Compositor, type Surface } from "./compositor.ts";
import type { Ime } from "./ime.ts";
import type { Selection } from "./selection.ts";
import type { TextInputs } from "./text_input.ts";
import type { Resource } from "./wayland.ts";

type Point = [x: number, y: number];

// KeyboardEvent.code（按键位置，与布局无关）对应的 Linux 键码
const KEYCODES: Record<string, number> = {};
const row = (first: number, codes: string) => codes.split(" ").forEach((code, i) => (KEYCODES[code] = first + i));
row(1, "Escape Digit1 Digit2 Digit3 Digit4 Digit5 Digit6 Digit7 Digit8 Digit9 Digit0 Minus Equal Backspace Tab");
row(16, "KeyQ KeyW KeyE KeyR KeyT KeyY KeyU KeyI KeyO KeyP BracketLeft BracketRight Enter ControlLeft");
row(30, "KeyA KeyS KeyD KeyF KeyG KeyH KeyJ KeyK KeyL Semicolon Quote Backquote ShiftLeft Backslash");
row(44, "KeyZ KeyX KeyC KeyV KeyB KeyN KeyM Comma Period Slash ShiftRight NumpadMultiply AltLeft Space CapsLock");
row(59, "F1 F2 F3 F4 F5 F6 F7 F8 F9 F10");
row(71, "Numpad7 Numpad8 Numpad9 NumpadSubtract Numpad4 Numpad5 Numpad6 NumpadAdd Numpad1 Numpad2 Numpad3 Numpad0 NumpadDecimal");
row(86, "IntlBackslash F11 F12");
row(96, "NumpadEnter ControlRight NumpadDivide");
row(102, "Home ArrowUp PageUp ArrowLeft ArrowRight End ArrowDown PageDown Insert Delete");
KEYCODES.AltRight = 100;

// 依次对应 MouseEvent.buttons 的各个二进制位：左、右、中、后退、前进
const BUTTONS = [0x110, 0x111, 0x112, 0x113, 0x114];
const SHIFT = 1, LOCK = 2, CONTROL = 4, ALT = 8, NUM = 16, SUPER = 64;
const MODIFIER_KEYCODES = new Set([29, 42, 54, 56, 58, 97, 100, 125, 126]);
const MAC = /^Mac/.test(navigator.platform); // 没有数字锁定，小键盘总是数字
// 桌面的快捷键大多用 Super，而浏览器和 macOS 会拦下 Cmd，所以用 Option 当 Super、Cmd 当 Alt。
const DESKTOP_KEYCODES: typeof KEYCODES = { ...KEYCODES, AltLeft: 125, AltRight: 126, MetaLeft: 56, MetaRight: 100 };

export class Input {
  compositor: Compositor;
  selection: Selection;
  textInputs: TextInputs;
  ime: Ime;
  focus: Surface | null = null; // 鼠标所在的 surface
  keyboardFocus: Surface | null = null;
  pressed = new Set<number>();
  at: Point | null = null; // 鼠标在画布上的位置，不在画布上时为空
  buttons = 0;
  modifiers = 0;
  locked = MAC ? NUM : 0;
  /** 最近一次按的是 Cmd+Shift+V */
  pasteWithShift = false;
  /** 正在移动或缩放的窗口，开始时鼠标的位置，以及窗口当时的位置和大小 */
  grab: { window: AppWindow; edge: number; start: Point; from: [...Point, ...Point] } | null = null;
  onKey = () => {};

  constructor(compositor: Compositor, canvas: HTMLCanvasElement, selection: Selection, textInputs: TextInputs, ime: Ime) {
    this.compositor = compositor;
    this.selection = selection;
    this.textInputs = textInputs;
    this.ime = ime;
    ime.onPlainKey = (event) => this.key(event, true);
    compositor.onLayout = () => {
      this.refocus();
      ime.update();
    };
    compositor.onActivate = (surface) => this.focusKeyboard(surface);
    compositor.onDestroy = (surface) => this.forget(surface);
    compositor.onGrab = (window, edge) => this.startGrab(window, edge);
    compositor.onDevice = (device) => {
      // 窗口先得到焦点、程序后取键盘时，补发一次。
      const surface = this.keyboardFocus;
      if (device.type === "wl_keyboard" && surface?.client === device.client) this.enterKeyboard(device, surface);
    };
    canvas.addEventListener("pointermove", (event) => this.move(event));
    canvas.addEventListener("mousedown", (event) => event.preventDefault()); // 焦点留在输入法的输入框上
    canvas.addEventListener("pointerdown", (event) => {
      ime.finish();
      canvas.setPointerCapture(event.pointerId);
      this.move(event);
    });
    canvas.addEventListener("pointerup", (event) => this.move(event));
    canvas.addEventListener("pointercancel", (event) => this.move(event));
    canvas.addEventListener("pointerleave", () => {
      this.at = null;
      this.focusPointer(null);
    });
    canvas.addEventListener("wheel", (event) => this.wheel(event), { passive: false });
    canvas.addEventListener("contextmenu", (event) => event.preventDefault());
    addEventListener("keydown", (event) => ime.keydown(event) || this.key(event, true));
    addEventListener("keyup", (event) => {
      ime.keyup(event);
      this.key(event, false);
    });
    addEventListener("blur", () => this.releaseKeys());
  }

  forget(surface: Surface) {
    if (this.focus === surface) this.focus = null;
    if (this.keyboardFocus === surface) this.keyboardFocus = this.textInputs.focus = null;
    if (this.grab?.window.surface === surface) this.grab = null;
  }

  position({ offsetX, offsetY }: MouseEvent): Point {
    const { density } = this.compositor;
    return [offsetX * density, offsetY * density];
  }

  // ---- 鼠标 ----

  pointers(surface: Surface | null, send: (pointer: Resource<"wl_pointer">) => void) {
    for (const pointer of surface?.client.all("wl_pointer") ?? []) {
      send(pointer);
      if (pointer.version >= 5) pointer.send("frame");
    }
  }

  focusPointer(surface: Surface | null, x = 0, y = 0) {
    if (surface === this.focus) return;
    const serial = this.compositor.nextSerial();
    this.pointers(this.focus, (pointer) => pointer.send("leave", serial, this.focus));
    this.focus = surface;
    this.pointers(surface, (pointer) => pointer.send("enter", serial, surface, x, y));
    if (!surface) this.compositor.onCursor(undefined);
  }

  /** 鼠标移动，或按键有变化。已按住一个键时，其他键的变化也只通过移动事件通知。 */
  move(event: PointerEvent) {
    event.preventDefault();
    const [px, py] = (this.at = this.position(event));
    if (this.grab) {
      this.dragTo(this.grab, px, py);
    } else if (this.buttons) {
      // 按住时一直由同一个 surface 接收
      const layer = this.compositor.layers().find((layer) => layer.surface === this.focus);
      if (layer) this.motion(event, px - layer.x, py - layer.y);
    } else {
      const hit = this.compositor.surfaceAt(px, py);
      if (hit && hit.surface === this.focus) this.motion(event, hit.x, hit.y);
      else this.refocus();
    }
    BUTTONS.forEach((code, bit) => {
      const down = (event.buttons >> bit) & 1;
      if (down !== ((this.buttons >> bit) & 1)) this.button(event, code, down);
    });
    this.buttons = event.buttons;
    if (this.grab && !this.buttons) this.endGrab();
    this.refocus();
  }

  /** 鼠标没动，但它下面的窗口可能变了。 */
  refocus() {
    if (!this.at || this.buttons || this.grab) return;
    const hit = this.compositor.surfaceAt(...this.at);
    this.focusPointer(hit?.surface ?? null, hit?.x, hit?.y);
  }

  motion(event: PointerEvent, x: number, y: number) {
    this.pointers(this.focus, (pointer) => pointer.send("motion", event.timeStamp, x, y));
  }

  button(event: PointerEvent, code: number, down: number) {
    if (this.grab) return;
    if (down) {
      const window = windowOf(this.focus);
      if (!window?.popup && this.compositor.popups.length) this.compositor.closePopups();
      if (window?.toplevel) this.compositor.activate(window);
    }
    const serial = this.compositor.nextSerial();
    this.pointers(this.focus, (pointer) => pointer.send("button", serial, event.timeStamp, code, down));
  }

  wheel(event: WheelEvent) {
    event.preventDefault();
    const unit = event.deltaMode === WheelEvent.DOM_DELTA_LINE ? 15 : 1;
    this.pointers(this.focus, (pointer) => {
      if (pointer.version >= 5) pointer.send("axis_source", 2);
      if (event.deltaY) pointer.send("axis", event.timeStamp, 0, event.deltaY * unit);
      if (event.deltaX) pointer.send("axis", event.timeStamp, 1, event.deltaX * unit);
    });
  }

  /** 程序请求移动或缩放窗口，之后的鼠标移动不再发给它。 */
  startGrab(window: AppWindow, edge: number) {
    if (!this.at || !this.buttons || (window.fills && !edge)) return;
    const [width, height] = extentOf(window);
    this.grab = { window, edge, start: this.at, from: [window.x, window.y, width, height] };
    window.edge = 0;
    window.fixed = [window.x + width, window.y + height];
    this.focusPointer(null);
  }

  dragTo({ window, edge, start, from }: NonNullable<Input["grab"]>, px: number, py: number) {
    const dx = px - start[0], dy = py - start[1];
    if (!edge) {
      return this.compositor.moveTo(window, from[0] + dx, from[1] + dy);
    }
    const width = from[2] + (edge & 8 ? dx : edge & 4 ? -dx : 0);
    const height = from[3] + (edge & 2 ? dy : edge & 1 ? -dy : 0);
    this.compositor.resizeTo(window, edge, width, height);
  }

  endGrab() {
    if (this.grab?.edge) this.compositor.finishResize(this.grab.window);
    this.grab = null;
  }

  // ---- 键盘 ----

  keyboards(send: (keyboard: Resource<"wl_keyboard">) => void) {
    this.keyboardFocus?.client.all("wl_keyboard").forEach(send);
  }

  focusKeyboard(surface: Surface | null) {
    if (surface === this.keyboardFocus) return;
    const serial = this.compositor.nextSerial();
    this.keyboards((keyboard) => keyboard.send("leave", serial, this.keyboardFocus));
    this.keyboardFocus = surface;
    this.selection.setFocus(surface?.client ?? null);
    this.textInputs.setFocus(surface);
    if (surface) this.keyboards((keyboard) => this.enterKeyboard(keyboard, surface));
  }

  enterKeyboard(keyboard: Resource<"wl_keyboard">, surface: Surface) {
    keyboard.send("enter", this.compositor.nextSerial(), surface, new Uint8Array());
    this.sendModifiers(keyboard);
  }

  sendModifiers(keyboard: Resource<"wl_keyboard">) {
    keyboard.send("modifiers", this.compositor.nextSerial(), this.modifiers, 0, this.locked, 0);
  }

  setModifiers(modifiers: number, locked: number) {
    if (modifiers === this.modifiers && locked === this.locked) return;
    Object.assign(this, { modifiers, locked });
    this.keyboards((keyboard) => this.sendModifiers(keyboard));
  }

  updateModifiers(event: KeyboardEvent) {
    const { desktop } = this.compositor;
    const modifiers =
      (event.shiftKey ? SHIFT : 0) |
      (event.ctrlKey ? CONTROL : 0) |
      (event.altKey ? (desktop ? SUPER : ALT) : 0) |
      (event.metaKey && desktop ? ALT : 0);
    const locked =
      (event.getModifierState("CapsLock") ? LOCK : 0) | (MAC || event.getModifierState("NumLock") ? NUM : 0);
    this.setModifiers(modifiers, locked);
  }

  key(event: KeyboardEvent, down: boolean) {
    const { desktop } = this.compositor;
    if (MAC && down && event.metaKey && event.key.toLowerCase() === "v") {
      // Cmd 在桌面里是 Alt。中间夹一个 Ctrl 再松开，否则有的程序以为是单按 Alt，会打开菜单。
      this.sendKey(event.timeStamp, KEYCODES.ControlLeft, true);
      this.releaseKeys();
      this.sendKey(event.timeStamp, KEYCODES.ControlLeft, false);
      this.pasteWithShift = event.shiftKey;
      // 交给浏览器，它随后发出 paste 事件；有的浏览器要求焦点在输入框上。
      return this.ime.box.focus({ preventScroll: true });
    }
    // macOS 上按着 Cmd 时收不到其他键的松开，所以先松开已按下的键。
    if (down && event.key === "Meta") this.releaseKeys((code) => !MODIFIER_KEYCODES.has(code));
    const code = (desktop ? DESKTOP_KEYCODES : KEYCODES)[event.code];
    // 窗口模式下 Cmd 组合键留给浏览器。
    if (!code || (event.metaKey && down && !desktop)) return;
    event.preventDefault();
    if (event.repeat || down === this.pressed.has(code)) return; // 重复由程序自己处理
    if (down) {
      this.pressed.add(code);
      this.onKey();
    } else {
      this.pressed.delete(code);
    }
    const modifier = MODIFIER_KEYCODES.has(code);
    if (!modifier) this.updateModifiers(event);
    this.sendKey(event.timeStamp, code, down);
    if (modifier) this.updateModifiers(event);
    // 同上，之后按下的键立即松开。
    if (down && event.metaKey && !modifier) this.key(event, false);
  }

  /** 内容已经准备好，替用户按下程序的粘贴快捷键；`code` 是当前布局里 V 的位置。终端要的 Shift 照旧。 */
  paste(code: string) {
    const modifiers = this.pasteWithShift ? ["ControlLeft", "ShiftLeft"] : ["ControlLeft"];
    const send = (down: boolean, ...codes: string[]) => codes.forEach((code) => this.sendKey(performance.now(), KEYCODES[code], down));
    send(true, ...modifiers);
    this.setModifiers(CONTROL | (this.pasteWithShift ? SHIFT : 0), this.locked);
    send(true, code);
    send(false, code, ...modifiers);
    this.setModifiers(0, this.locked);
  }

  sendKey(time: number, code: number, down: boolean) {
    this.keyboards((keyboard) => keyboard.send("key", this.compositor.nextSerial(), time, code, down ? 1 : 0));
  }

  releaseKeys(which: (code: number) => boolean = () => true) {
    for (const code of [...this.pressed].filter(which)) {
      this.pressed.delete(code);
      this.sendKey(performance.now(), code, false);
    }
    if (!this.pressed.size) this.setModifiers(0, this.locked);
  }
}

function windowOf(surface: Surface | null | undefined) {
  while (surface?.parent) surface = surface.parent;
  return surface?.window;
}
