// Receives text typed with the input method of the computer running the browser.
//
// Browsers only use the input method for a focused text field, so an invisible one sits at the
// program's cursor. It loses focus while the program is not accepting text, so keys then bypass the
// input method.
import type { Compositor } from "./compositor.ts";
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
  onPlainKey: (event: KeyboardEvent) => void = () => {};

  constructor(compositor: Compositor, box: HTMLTextAreaElement, targets: TextTarget[]) {
    this.compositor = compositor;
    this.box = box;
    this.targets = targets;
    box.addEventListener("compositionstart", () => (this.composing = true));
    box.addEventListener("input", () => this.input());
    box.addEventListener("compositionend", ({ data }) => {
      this.composing = false;
      box.value = "";
      this.send({ commit: data });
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
    // Send a key rather than text, so that the program's shortcuts and key repeat work.
    if (key && value === key.key) this.onPlainKey(key);
    else if (value) this.send({ commit: value });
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
   * The text field follows the program's cursor, and the candidate window follows the text field.
   */
  update() {
    const cursor: Rect | null | undefined = this.suspended ? null : this.target?.cursor;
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
 * The input method inside the remote desktop, connected through maypipe-web's `--ime`.
 *
 * A desktop shows itself as a single window and does not tell us about the text fields inside, so
 * it is contacted separately.
 */
export class RemoteIme implements TextTarget {
  compositor: Compositor;
  socket!: WebSocket;
  layout: string;
  cursor: Rect | null = null;

  constructor(compositor: Compositor, url: URL, layout: string) {
    this.compositor = compositor;
    this.layout = layout;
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
      const input: { cursor: Rect | null } | null = JSON.parse(data);
      this.cursor = input && (input.cursor ?? [0, this.compositor.size[1], 0, 0]);
      this.compositor.schedule();
    };
    this.socket.onclose = () => {
      this.cursor = null;
      this.compositor.schedule();
      // never connected, so the feature is not available
      if (opened) setTimeout(() => this.connect(url), 1000);
    };
  }

  compose(composition: Composition) {
    if (this.socket.readyState === WebSocket.OPEN) this.socket.send(JSON.stringify(composition));
  }
}
