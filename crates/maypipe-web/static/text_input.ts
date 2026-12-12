// text-input-v3 协议：程序告诉我们输入框在哪，我们把输入法的结果发给它。
import type { Compositor, Surface } from "./compositor.ts";
import type { Rect } from "./renderer.ts";
import type { Resource } from "./wayland.ts";

const PASSWORD = 8, PIN = 9;

/** 输入法一次操作的结果。 */
export interface Composition {
  /** 确定下来的文字 */
  commit: string;
  /** 还在拼写的文字，空表示没有 */
  preedit: string;
  /** 光标或选中部分在 `preedit` 里的 UTF-8 字节范围 */
  cursor: [start: number, end: number];
}

/** 能接收文字的地方。 */
export interface TextTarget {
  /** 光标在画布上的位置；`null` 表示现在不能输入文字 */
  readonly cursor: Rect | null;
  compose(composition: Composition): void;
}

/** 程序对输入框的描述。 */
interface Settings {
  cursor?: Rect;
  purpose?: number;
}

interface TextInput {
  /** 收到过多少次 commit；`done` 要带上它，程序据此判断结果是否过时 */
  serial: number;
  enabled: boolean;
  /** 程序正显示着拼写内容 */
  composing: boolean;
  current: Settings;
  pending: Settings;
  pendingEnable?: boolean;
}

declare module "./wayland.ts" {
  interface State {
    zwp_text_input_v3: TextInput;
  }
}

export class TextInputs implements TextTarget {
  compositor: Compositor;
  focus: Surface | null = null;

  constructor(compositor: Compositor) {
    this.compositor = compositor;
    compositor.handlers.zwp_text_input_manager_v3 = {
      get_text_input: (_, input) => {
        Object.assign(input, { serial: 0, enabled: false, composing: false, current: {}, pending: {} });
        // 窗口先得到焦点、程序后取输入法时，补发一次。
        if (this.focus?.client === input.client) input.send("enter", this.focus);
      },
    };
    compositor.handlers.zwp_text_input_v3 = {
      enable: (input) => (input.pendingEnable = true),
      disable: (input) => (input.pendingEnable = false),
      set_cursor_rectangle: (input, ...cursor) => (input.pending.cursor = cursor),
      set_content_type: (input, hint, purpose) => (input.pending.purpose = purpose),
      // 光标前后的文字用不上，输入法只在重新转换已有文字时需要。
      set_surrounding_text() {},
      set_text_change_cause() {},
      commit: (input) => {
        if (commit(input)) input.send("done", input.serial);
        compositor.schedule();
      },
    };
  }

  get inputs() {
    return this.focus?.client.all("zwp_text_input_v3") ?? [];
  }

  /** 正在接收文字的输入框。密码框不经过输入法。 */
  get active() {
    return this.inputs.find(({ enabled, current }) => enabled && current.purpose !== PASSWORD && current.purpose !== PIN);
  }

  /** 跟随键盘焦点。 */
  setFocus(surface: Surface | null) {
    for (const input of this.inputs) {
      input.send("leave", this.focus);
      // 之后程序须重新 enable，只有计数延续。
      Object.assign(input, { enabled: false, composing: false, current: {}, pending: {}, pendingEnable: undefined });
    }
    this.focus = surface;
    for (const input of this.inputs) input.send("enter", surface);
    this.compositor.schedule();
  }

  get cursor(): Rect | null {
    const input = this.active;
    const layer = input && this.compositor.layers().find((layer) => layer.surface === this.focus);
    if (!layer) return null;
    const [x, y, width, height] = input.current.cursor ?? [0, layer.h, 0, 0]; // 没说在哪就放在左下角
    return [layer.x + x, layer.y + y, width, height];
  }

  compose({ commit, preedit, cursor }: Composition) {
    const input = this.active;
    if (!input) return;
    // 每次 done 都会清掉上一次的拼写内容，所以没有时不发就是清除。
    if (preedit) input.send("preedit_string", preedit, ...cursor);
    if (commit) input.send("commit_string", commit);
    input.composing = preedit !== "";
    input.send("done", input.serial);
  }
}

/**
 * 程序提交了对输入框的描述，返回要不要立刻应答。
 *
 * Chrome 收到应答才会发下一批描述，不应答就一直不知道光标在哪。但有两种情况不能应答：
 * - 没有变化：GTK 每次收到应答都会再提交，会没完没了。
 * - 拼写中：不带拼写内容的 done 会把它清掉；反正下一个按键就会应答。
 */
function commit(input: Resource<"zwp_text_input_v3">) {
  const { pendingEnable, pending, current } = input;
  input.serial = (input.serial + 1) >>> 0;
  if (pendingEnable !== undefined) {
    input.enabled = pendingEnable;
    input.composing &&= pendingEnable;
  }
  // 协议规定 enable 会清掉之前的描述
  input.current = { ...(pendingEnable === undefined ? current : {}), ...pending };
  input.pending = {};
  input.pendingEnable = undefined;
  const changed = pendingEnable !== undefined || `${current.cursor}` !== `${input.current.cursor}` || current.purpose !== input.current.purpose;
  return changed && input.enabled && !input.composing;
}
