// Receives text typed with the input method of the computer running the browser.
//
// Browsers only use the input method for a focused text field, so an invisible one sits at the
// program's cursor. It loses focus while the program is not accepting text, so keys then bypass the
// input method.
import type { Compositor, Surface } from "./compositor.ts";
import type { Composition, TextTarget } from "./text_input.ts";
import type { Rect } from "./renderer.ts";

/** `keyCode` always has this value for keys handled by the input method. */
const HANDLED_BY_IME = 229;

export class Ime {
  compositor: Compositor;
  box: HTMLTextAreaElement;
  targets: TextTarget[];
  composing = false;
  /** Option is held: on macOS it types special characters, but here it is for shortcuts */
  suspended = false;
  /** Keys handled by the input method whose outcome is not known yet */
  handled: KeyboardEvent | null = null;
  /** A plain character the input method let through unchanged */
  /** A plain character the input method let through unchanged; `false` if it is no known key */
  onPlainKey: (event: KeyboardEvent) => boolean = () => false;
  leaving = 0;

  constructor(compositor: Compositor, box: HTMLTextAreaElement, targets: TextTarget[]) {
    this.compositor = compositor;
    this.box = box;
    this.targets = targets;
    box.addEventListener("compositionstart", () => (this.composing = true));
    box.addEventListener("input", (event) => {
      // Safari on iPhones may finish without compositionend when a candidate is chosen, and does
      // not mark the pinyin before that as composing, but still calls it composition text.
      const { isComposing, inputType } = event as InputEvent;
      if (!isComposing && inputType !== "insertCompositionText") this.composing = false;
      this.input();
    });
    box.addEventListener("compositionend", ({ data }) => {
      this.composing = false;
      const commit = data || box.value;
      box.value = "";
      this.send({ commit });
    });
  }

  get target() {
    return this.targets.find(({ cursor }) => cursor);
  }

  send({ commit = "", preedit = "", cursor = [0, 0] }: Partial<Composition>) {
    this.target?.compose({ commit, preedit, cursor });
  }

  input() {
    const { value, selectionStart, selectionEnd } = this.box;
    if (this.composing) {
      const bytes = (end: number) => new TextEncoder().encode(value.slice(0, end)).length;
      return this.send({ preedit: value, cursor: [bytes(selectionStart), bytes(selectionEnd)] });
    }
    this.box.value = "";
    const key = this.handled;
    this.handled = null;
    // Send a key rather than text, so that the program's shortcuts and key repeat work. Phones
    // give no usable key.
    if (key && value === key.key && this.onPlainKey(key)) return;
    if (value) this.send({ commit: value });
  }

  /** Whether the input method has handled this key, so it need not go to the program. */
  keydown(event: KeyboardEvent) {
    this.suspended = event.altKey && !this.composing;
    this.update();
    const shortcut = !this.composing && (event.altKey || event.ctrlKey || event.metaKey);
    this.handled = !shortcut && event.keyCode === HANDLED_BY_IME ? event : null;
    return this.handled !== null || event.isComposing;
  }

  keyup(event: KeyboardEvent) {
    this.suspended &&= event.altKey;
    this.update();
  }

  /** Clicking elsewhere keeps the unfinished text as it is, like Mac apps do. */
  finish() {
    if (this.composing) this.box.blur(); // the browser then commits the text
  }

  /**
   * Phones only show their keyboard for a text field focused right as it is touched, but the
   * program says whether a text field was touched only later. So focus first, and let go if not.
   */
  touched() {
    this.box.focus({ preventScroll: true });
    setTimeout(() => this.update(), 1500);
  }

  /**
   * The text field follows the program's cursor, and the candidate window follows the text field.
   */
  update() {
    const cursor: Rect | null | undefined = this.suspended ? null : this.target?.cursor;
    clearTimeout(this.leaving);
    if (!cursor && this.compositor.fillPage) {
      // The keyboard would go and come back while the program lays itself out for the new size.
      this.leaving = setTimeout(() => this.target?.cursor || this.box.blur(), 800);
      return;
    }
    if (!cursor) return this.box.blur();
    const [x, y, , height] = cursor.map((value) => value / this.compositor.density);
    const { canvas } = this.compositor.renderer;
    const size = Math.max(height, 12);
    const style = this.box.style;
    style.left = `${clamp(x, canvas.clientWidth - 1)}px`;
    style.top = `${clamp(y, canvas.clientHeight - size)}px`;
    style.height = style.lineHeight = `${size}px`;
    style.fontSize = `${size * 0.8}px`;
    if (document.activeElement !== this.box) this.box.focus({ preventScroll: true });
  }
}

const clamp = (value: number, max: number) => Math.max(0, Math.min(value, max));

/**
 * Text fields that do not use the Wayland protocol, reported by the server. There are two kinds:
 *
 * - inside a remote desktop, which shows itself as a single window; maypipe-web's `--ime` connects
 *   to its input method.
 * - of programs that use IBus, such as those with an older Qt; the server poses as it, see
 *   `crates/ibus`. The cursor is then relative to the window with the keyboard focus, in pixels.
 */
export class RemoteIme implements TextTarget {
  compositor: Compositor;
  socket!: WebSocket;
  layout: string;
  /** `null` while there is no text field, `{ cursor: null }` if its place is not known */
  input: { cursor: Rect | null } | null = null;
  /** The window with the keyboard focus; `undefined` for a desktop */
  focus?: () => Surface | null;

  constructor(compositor: Compositor, url: URL, layout: string, focus?: () => Surface | null) {
    this.compositor = compositor;
    this.layout = layout;
    this.focus = focus;
    this.connect(url);
  }

  connect(url: URL) {
    let opened = false;
    this.socket = new WebSocket(url);
    this.socket.onopen = () => {
      opened = true;
      this.socket.send(JSON.stringify({ layout: this.layout }));
    };
    this.socket.onmessage = ({ data }) => {
      this.input = JSON.parse(data);
      this.compositor.schedule();
    };
    this.socket.onclose = () => {
      this.input = null;
      this.compositor.schedule();
      // never connected, so the feature is not available
      if (opened) setTimeout(() => this.connect(url), 1000);
    };
  }

  get cursor(): Rect | null {
    if (!this.input) return null;
    const { cursor } = this.input;
    // if the place is not known, use the bottom-left corner
    if (!this.focus) return cursor ?? [0, this.compositor.size[1], 0, 0];
    const surface = this.focus();
    const layer = this.compositor.layers().find((layer) => layer.surface === surface);
    if (!surface || !layer) return null;
    const [x, y, width, height] = cursor?.map((value) => value / surface.scale) ?? [0, layer.h, 0, 0];
    return [layer.x + x, layer.y + y, width, height];
  }

  compose(composition: Composition) {
    if (this.socket.readyState === WebSocket.OPEN) this.socket.send(JSON.stringify(composition));
  }
}
