// Passes the page's mouse and keyboard events to Wayland programs.
import { extentOf, type AppWindow, type Compositor, type Surface } from "./compositor.ts";
import type { Ime } from "./ime.ts";
import type { Selection } from "./selection.ts";
import type { TextInputs } from "./text_input.ts";
import type { Resource } from "./wayland.ts";

type Point = [x: number, y: number];

// Linux key codes for KeyboardEvent.code (physical position, independent of the layout)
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

// One per bit of MouseEvent.buttons: left, right, middle, back, forward
const BUTTONS = [0x110, 0x111, 0x112, 0x113, 0x114];
const SHIFT = 1, LOCK = 2, CONTROL = 4, ALT = 8, NUM = 16, SUPER = 64;
const MODIFIER_KEYCODES = new Set([29, 42, 54, 56, 58, 97, 100, 125, 126]);
const MAC = /^Mac/.test(navigator.platform); // there is no Num Lock; the keypad always types digits
// Desktop shortcuts mostly use Super, but browsers and macOS intercept Cmd, so Option acts as Super
// and Cmd as Alt.
const DESKTOP_KEYCODES: typeof KEYCODES = { ...KEYCODES, AltLeft: 125, AltRight: 126, MetaLeft: 56, MetaRight: 100 };

export class Input {
  compositor: Compositor;
  selection: Selection;
  textInputs: TextInputs;
  ime: Ime;
  focus: Surface | null = null; // the surface under the mouse
  keyboardFocus: Surface | null = null;
  pressed = new Set<number>();
  at: Point | null = null; // the mouse's position on the canvas, or null when outside
  buttons = 0;
  modifiers = 0;
  locked = MAC ? NUM : 0;
  /** The last press was Cmd+Shift+V */
  pasteWithShift = false;
  /**
   * The window being moved or resized, where the mouse started, and the window's position and size
   * at that time
   */
  grab: { window: AppWindow; edge: number; start: Point; from: [...Point, ...Point] } | null = null;
  onKey = () => {};

  constructor(compositor: Compositor, canvas: HTMLCanvasElement, selection: Selection, textInputs: TextInputs, ime: Ime) {
    this.compositor = compositor;
    this.selection = selection;
    this.textInputs = textInputs;
    this.ime = ime;
    ime.onPlainKey = (event) => {
      const known = (compositor.desktop ? DESKTOP_KEYCODES : KEYCODES)[event.code] !== undefined;
      if (known) this.key(event, true);
      return known;
    };
    compositor.onLayout = () => {
      this.refocus();
      ime.update();
    };
    compositor.onActivate = (surface) => this.focusKeyboard(surface);
    compositor.onDestroy = (surface) => this.forget(surface);
    compositor.onGrab = (window, edge) => this.startGrab(window, edge);
    compositor.onDevice = (device) => {
      // Sent again when a program requests the keyboard after its window already has focus.
      const surface = this.keyboardFocus;
      if (device.type === "wl_keyboard" && surface?.client === device.client) this.enterKeyboard(device, surface);
    };
    canvas.addEventListener("pointermove", (event) => this.move(event));
    // keep the focus on the input method's text field
    canvas.addEventListener("mousedown", (event) => event.preventDefault());
    canvas.addEventListener("pointerdown", (event) => {
      ime.finish();
      canvas.setPointerCapture(event.pointerId);
      this.move(event);
    });
    canvas.addEventListener("pointerup", (event) => {
      this.move(event);
      if (event.pointerType === "touch") ime.touched();
    });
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

  // ---- Mouse ----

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

  /**
   * The mouse moved or its buttons changed. While one button is held, changes to the others are
   * also only reported through move events.
   */
  move(event: PointerEvent) {
    event.preventDefault();
    const [px, py] = (this.at = this.position(event));
    if (this.grab) {
      this.dragTo(this.grab, px, py);
    } else if (this.buttons) {
      // The same surface keeps receiving events while a button is held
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

  /** The mouse did not move, but the window under it may have changed. */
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

  /** The program asked to move or resize its window; it gets no mouse movement after that. */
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

  // ---- Keyboard ----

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
      // Cmd is Alt in a desktop. Press Ctrl in between before releasing, or some programs take it
      // for a lone Alt and open their menu.
      this.sendKey(event.timeStamp, KEYCODES.ControlLeft, true);
      this.releaseKeys();
      this.sendKey(event.timeStamp, KEYCODES.ControlLeft, false);
      this.pasteWithShift = event.shiftKey;
      // Leave it to the browser, which then fires a paste event. Some browsers need the focus on a
      // text field.
      return this.ime.box.focus({ preventScroll: true });
    }
    // macOS does not report other keys being released while Cmd is held, so release the pressed
    // ones first.
    if (down && event.key === "Meta") this.releaseKeys((code) => !MODIFIER_KEYCODES.has(code));
    const code = (desktop ? DESKTOP_KEYCODES : KEYCODES)[event.code];
    // In window mode, Cmd combinations are left to the browser.
    if (!code || (event.metaKey && down && !desktop)) return;
    event.preventDefault();
    // programs handle key repeat themselves
    if (event.repeat || down === this.pressed.has(code)) return;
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
    // As above; keys pressed from here on are released immediately.
    if (down && event.metaKey && !modifier) this.key(event, false);
  }

  /**
   * The content is ready, so press the program's paste shortcut for the user. `code` is where V is
   * in the current layout. Shift is kept for terminals.
   */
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
