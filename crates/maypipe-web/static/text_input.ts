// The text-input-v3 protocol: programs tell us where the text field is, and we send them the input
// method's results.
import type { Compositor, Surface } from "./compositor.ts";
import type { Rect } from "./renderer.ts";
import type { Resource } from "./wayland.ts";

const PASSWORD = 8, PIN = 9;

/** The result of one input method action. */
export interface Composition {
  /** Committed text */
  commit: string;
  /** Text still being composed; empty if there is none */
  preedit: string;
  /** The cursor or selection in `preedit`, as a range of UTF-8 bytes */
  cursor: [start: number, end: number];
}

/** Something that can receive text. */
export interface TextTarget {
  /** The cursor's position on the canvas; `null` means text cannot be entered now */
  readonly cursor: Rect | null;
  compose(composition: Composition): void;
}

/** The program's description of its text field. */
interface Settings {
  cursor?: Rect;
  purpose?: number;
}

interface TextInput {
  /**
   * How many commits were received. `done` must carry it so that the program can tell whether a
   * result is outdated
   */
  serial: number;
  enabled: boolean;
  /** The program is showing composed text */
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
        // Sent again when a program requests the input method after its window already has focus.
        if (this.focus?.client === input.client) input.send("enter", this.focus);
      },
    };
    compositor.handlers.zwp_text_input_v3 = {
      enable: (input) => (input.pendingEnable = true),
      disable: (input) => (input.pendingEnable = false),
      set_cursor_rectangle: (input, ...cursor) => (input.pending.cursor = cursor),
      set_content_type: (input, hint, purpose) => (input.pending.purpose = purpose),
      // The text around the cursor is not used; input methods only need it to reconvert existing
      // text.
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

  /** The text field receiving text. Password fields bypass the input method. */
  get active() {
    return this.inputs.find(({ enabled, current }) => enabled && current.purpose !== PASSWORD && current.purpose !== PIN);
  }

  /** Follows the keyboard focus. */
  setFocus(surface: Surface | null) {
    for (const input of this.inputs) {
      input.send("leave", this.focus);
      // The program has to enable it again afterwards; only the count carries on.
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
    // if no place was given, use the bottom-left corner
    const [x, y, width, height] = input.current.cursor ?? [0, layer.h, 0, 0];
    return [layer.x + x, layer.y + y, width, height];
  }

  compose({ commit, preedit, cursor }: Composition) {
    const input = this.active;
    if (!input) return;
    // Every done clears the previous composed text, so sending none clears it.
    if (preedit) input.send("preedit_string", preedit, ...cursor);
    if (commit) input.send("commit_string", commit);
    input.composing = preedit !== "";
    input.send("done", input.serial);
  }
}

/**
 * The program committed a description of its text field. Returns whether to answer right away.
 *
 * Chrome only sends its next description after an answer; without one we would never learn where
 * the cursor is. There are two cases where we must not answer:
 * - Nothing changed: GTK commits again after every answer, so this would never end.
 * - While composing: a done without composed text would clear it, and the next key is answered
 *   anyway.
 */
function commit(input: Resource<"zwp_text_input_v3">) {
  const { pendingEnable, pending, current } = input;
  input.serial = (input.serial + 1) >>> 0;
  if (pendingEnable !== undefined) {
    input.enabled = pendingEnable;
    input.composing &&= pendingEnable;
  }
  // The protocol says enable resets the earlier description
  input.current = { ...(pendingEnable === undefined ? current : {}), ...pending };
  input.pending = {};
  input.pendingEnable = undefined;
  const changed = pendingEnable !== undefined || `${current.cursor}` !== `${input.current.cursor}` || current.purpose !== input.current.purpose;
  return changed && input.enabled && !input.composing;
}
