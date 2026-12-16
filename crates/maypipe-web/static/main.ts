// Entry point: connects to the local forwarder and hands waypipe's connections to the compositor.
import { Clipboard } from "./clipboard.ts";
import { Compositor, PLAYS_VIDEO } from "./compositor.ts";
import { tr } from "./i18n.ts";
import { Ime, RemoteIme } from "./ime.ts";
import { Input } from "./input.ts";
import { canPlayVideo } from "./painting.ts";
import { Renderer } from "./renderer.ts";
import { Selection } from "./selection.ts";
import { TextInputs, type TextTarget } from "./text_input.ts";
import type { Client } from "./wayland.ts";
import { Waypipe } from "./waypipe.ts";

// Chromium only
declare global {
  interface Navigator {
    keyboard?: { getLayoutMap(): Promise<Map<string, string>> };
  }
}

const canvas = document.querySelector("canvas")!;
const status = document.querySelector("#status")!;
const options = new URLSearchParams(location.search);
/** `maypipe-relay` keeps the programs, so they are still there after a disconnection. */
const attached = options.has("attach");

/**
 * Follows the Mac's keyboard layout by looking at what the Q key types. If the browser cannot tell,
 * uses `?layout=` from the address.
 */
async function layout() {
  const wanted = options.get("layout");
  if (wanted) return wanted === "dvorak" ? "dvorak" : "us";
  const keys = await navigator.keyboard?.getLayoutMap().catch(() => null);
  return keys?.get("KeyQ") === "'" ? "dvorak" : "us";
}

const keyboardLayout = await layout();
const playsVideo = await canPlayVideo();
const keymap = await (await fetch(`${keyboardLayout}.xkb`)).text();
const webSocketURL = (path: string) => new URL(path, location.href.replace(/^http/, "ws"));
const compositor = new Compositor(new Renderer(canvas), keymap, {
  desktop: options.has("desktop"),
  unscaled: options.has("unscaled"),
  fillPage: matchMedia("(pointer: coarse)").matches,
});
const selection = new Selection(compositor);
const clipboard = new Clipboard(selection);
const textInputs = new TextInputs(compositor);
const targets: TextTarget[] = [textInputs];
if (compositor.desktop) targets.push(new RemoteIme(compositor, webSocketURL("ime"), keyboardLayout));
else if (attached) {
  targets.push(new RemoteIme(compositor, webSocketURL("ime"), keyboardLayout, () => textInputs.focus));
}
const ime = new Ime(compositor, document.querySelector("textarea")!, targets);
const input = new Input(compositor, canvas, selection, textInputs, ime);
clipboard.onPaste = () => input.paste(keyboardLayout === "dvorak" ? "Period" : "KeyV");
new ResizeObserver(() => compositor.resize()).observe(canvas);
// On iPhones the keyboard covers the page instead of making it smaller, and would hide the program's
// text field at the bottom. So move the page up until its bottom is just above the keyboard,
// unless it is zoomed in. Resizing the program instead makes it drop its text field for a while,
// which hides the keyboard. The transform also moves the input method's text field along.
const viewport = globalThis.visualViewport;
if (compositor.fillPage && viewport) {
  const fit = () => {
    const covered = viewport.scale < 1.01 && viewport.height < document.documentElement.clientHeight;
    const shift = viewport.offsetTop + viewport.height - document.documentElement.clientHeight;
    document.body.style.transform = covered ? `translateY(${shift}px)` : "";
  };
  // It changes several times while the keyboard moves.
  let settling = 0;
  const settle = () => {
    clearTimeout(settling);
    settling = setTimeout(fit, 200);
  };
  viewport.addEventListener("resize", settle);
  viewport.addEventListener("scroll", settle);
}

// TEMPORARY: what the input method does on phones, without the text, sent to the server's log.
if (compositor.fillPage) {
  const box = document.querySelector("textarea")!;
  const trace: string[] = [];
  const types = ["keydown", "keyup", "beforeinput", "input", "compositionstart", "compositionupdate", "compositionend", "focus", "blur"];
  for (const type of types) {
    document.addEventListener(type, (event) => {
      if (event.target !== box) return;
      const e = event as InputEvent & KeyboardEvent & CompositionEvent;
      const key = e.key === undefined ? "" : e.key.length > 1 && box.value && e.key === box.value ? "=text" : e.key.length;
      const fields = [type, e.inputType ?? "", e.isComposing ?? "", e.keyCode ?? "", e.code ?? "", key, e.data?.length ?? "", box.value.length];
      trace.push(fields.join(":") + ` ime=${ime.composing ? 1 : 0}${ime.target ? "t" : "-"}`);
    }, true);
  }
  const send = ime.send.bind(ime);
  ime.send = (composition) => {
    trace.push(`send:${composition.commit?.length ?? 0}:${composition.preedit?.length ?? 0}:${ime.target ? "t" : "-"}`);
    send(composition);
  };
  globalThis.visualViewport?.addEventListener("resize", () => trace.push(`viewport:${Math.round(visualViewport!.height)}:${Math.round(visualViewport!.offsetTop)}`));
  setInterval(() => {
    if (trace.length) void fetch("log", { method: "POST", body: trace.splice(0).join("\n") }).catch(() => {});
  }, 1000);
}
// Moving to a display with a different scale does not change the page's size, so listen for it
// separately.
(function watchScale() {
  matchMedia(`(resolution: ${devicePixelRatio}dppx)`).addEventListener("change", () => {
    compositor.resize();
    watchScale();
  }, { once: true });
})();

compositor.onTitle = (title) => (document.title = title || "maypipe");
compositor.onCursor = (image, scale, x, y) => {
  if (image === undefined) return (canvas.style.cursor = "default");
  if (!image) return (canvas.style.cursor = "none");
  const picture = Object.assign(document.createElement("canvas"), { width: image.width, height: image.height });
  picture.getContext("2d")!.putImageData(image, 0, 0);
  canvas.style.cursor = `image-set(url(${picture.toDataURL()}) ${scale}x) ${x} ${y}, default`;
};

// Time from a key press to the new picture being drawn, and the amount of data received
const stats = { delays: [] as number[], bytes: 0, frames: 0, busy: 0 };
let pressedAt = 0, drewNew = false, shown = false;
input.onKey = () => {
  if (pressedAt) return;
  pressedAt = performance.now();
  drewNew = false;
};
compositor.onPaint = () => (drewNew = true);
compositor.onDraw = () => {
  stats.frames++;
  if (!shown && compositor.windows.length) {
    shown = true;
    status.textContent = "";
  }
  if (!pressedAt || !drewNew) return;
  stats.delays.push(performance.now() - pressedAt);
  pressedAt = 0;
  const recent = stats.delays.slice(-20).sort((a, b) => a - b);
  const delay = recent[recent.length >> 1].toFixed(0), megabytes = (stats.bytes / 1e6).toFixed(1);
  status.textContent = tr(`Key to picture ${delay} ms, received ${megabytes} MB`, `按键到画面 ${delay} ms，已收 ${megabytes} MB`);
};

/** Sent by the server when the program has ended, see src/main.rs */
const EXITED = "exited";
/** Likewise when another display shows the programs now */
const REPLACED = "replaced";
let replaced = false, exited = false;
status.textContent = tr("Connecting…", "正在连接…");
const socket = new WebSocket(webSocketURL("connect"));
socket.binaryType = "arraybuffer";
const links = new Map<number, { waypipe: Waypipe; client: Client }>();

// Each message is a 4-byte connection number plus data; no data means the connection closed, and
// number 0 is for control messages. See src/links.rs.
function open(id: number) {
  const send = (bytes: Uint8Array) => {
    const message = new Uint8Array(4 + bytes.length);
    new DataView(message.buffer).setUint32(0, id, true);
    message.set(bytes, 4);
    if (socket.readyState === WebSocket.OPEN) socket.send(message);
  };
  const waypipe = new Waypipe(send, (view, files) => client.receive(view, files));
  const control = (...words: number[]) => {
    if (socket.readyState === WebSocket.OPEN) socket.send(new Uint32Array([0, id, ...words]));
  };
  const client: Client = compositor.addClient(waypipe, control);
  waypipe.onUpdate = (update) => compositor.update(client, update);
  if (playsVideo) control(PLAYS_VIDEO, 1);
  const link = { waypipe, client };
  links.set(id, link);
  return link;
}

socket.onmessage = ({ data }) => {
  if (data === EXITED) {
    exited = !compositor.desktop;
    return (status.textContent = tr("The remote program has exited", "远端程序已结束"));
  }
  if (data === REPLACED) {
    replaced = true;
    return (status.textContent = tr("Opened elsewhere. Reload the page to continue here.", "已在别处打开，刷新页面可以接回来"));
  }
  if (typeof data === "string") return (status.textContent = data);
  const started = performance.now();
  const id = new DataView(data).getUint32(0, true);
  stats.bytes += data.byteLength;
  if (data.byteLength === 4) {
    const link = links.get(id);
    links.delete(id);
    if (link) {
      compositor.removeClient(link.client);
      link.waypipe.close();
    }
  } else {
    const { waypipe } = links.get(id) ?? open(id);
    waypipe.receive(new Uint8Array(data, 4));
    waypipe.acknowledge();
  }
  stats.busy += performance.now() - started;
};
socket.onopen = () => (status.textContent = tr("Starting the remote program…", "正在启动远端程序…"));
socket.onclose = () => {
  // if nothing was ever shown, keep the reason on screen
  if (replaced) return;
  if ((compositor.desktop || attached) && shown && !exited) return reconnect();
  status.textContent += "\n" + tr("Disconnected", "连接已断开");
};

/**
 * Connections drop after sleep, a network change, or when a phone puts the page in the background.
 * Reopening the page picks up where it left off.
 */
async function reconnect() {
  status.textContent = tr("Disconnected, reconnecting…", "连接已断开，正在重新连接…");
  for (;;) {
    await new Promise((resolve) => setTimeout(resolve, 1000));
    if (document.hidden) continue;
    // Make sure the server can be reached, or reloading would only show the browser's error page.
    // An expired login answers with a redirect, which also needs a reload.
    const reply = await fetch(location.href, { redirect: "manual", signal: AbortSignal.timeout(5000) }).catch(() => null);
    if (reply?.ok || reply?.type === "opaqueredirect") return location.reload();
  }
}
Object.assign(window, { compositor, stats }); // for debugging
