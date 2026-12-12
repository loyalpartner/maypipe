// 接收浏览器所在电脑的输入法打出的文字。
//
// 浏览器只让获得焦点的输入框用输入法，所以在程序的光标处放一个看不见的输入框；
// 程序不在输入文字时让它失去焦点，按键就不会经过输入法。
import type { Compositor } from "./compositor.ts";
import type { Composition, TextTarget } from "./text_input.ts";
import type { Rect } from "./renderer.ts";

/** 输入法处理过的按键，`keyCode` 都是这个值。 */
const HANDLED_BY_IME = 229;

export class Ime {
  compositor: Compositor;
  box: HTMLTextAreaElement;
  targets: TextTarget[];
  composing = false;
  /** 按着 Option：它在 macOS 上会打出特殊字符，而这里要当作快捷键 */
  suspended = false;
  /** 被输入法处理、还不知道结果的按键 */
  handled: KeyboardEvent | null = null;
  /** 输入法原样放行的普通字符 */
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
    // 发按键而不是文字，程序的快捷键、长按重复才正常。
    if (key && value === key.key) this.onPlainKey(key);
    else if (value) this.send({ commit: value });
  }

  /** 按下的键是否已被输入法处理，不用再发给程序。 */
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

  /** 点击别处时，和 Mac 程序一样把没拼完的内容原样留下。 */
  finish() {
    if (this.composing) this.box.blur(); // 浏览器随即确定文字
  }

  /** 输入框跟着程序的光标，输入法的候选框又跟着输入框。 */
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
 * 远端桌面里的输入法，经 maypipe-web 的 `--ime` 连接。
 *
 * 桌面只是把自己显示成一个窗口，不会把里面的输入框告诉我们，所以要另外联系它。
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
      if (opened) setTimeout(() => this.connect(url), 1000); // 没连上过，就是没有这个功能
    };
  }

  compose(composition: Composition) {
    if (this.socket.readyState === WebSocket.OPEN) this.socket.send(JSON.stringify(composition));
  }
}
