// 入口：连上本机的转发程序，把各条 waypipe 连接交给合成器。
import { Clipboard } from "./clipboard.ts";
import { Compositor, PLAYS_VIDEO } from "./compositor.ts";
import { Ime, RemoteIme } from "./ime.ts";
import { Input } from "./input.ts";
import { canPlayVideo } from "./painting.ts";
import { Renderer } from "./renderer.ts";
import { Selection } from "./selection.ts";
import { TextInputs, type TextTarget } from "./text_input.ts";
import type { Client } from "./wayland.ts";
import { Waypipe } from "./waypipe.ts";

// 只有 Chromium 有
declare global {
  interface Navigator {
    keyboard?: { getLayoutMap(): Promise<Map<string, string>> };
  }
}

const canvas = document.querySelector("canvas")!;
const status = document.querySelector("#status")!;
const options = new URLSearchParams(location.search);

/** 跟随 Mac 的键盘布局：看 Q 键位上打出的是什么字符。浏览器查不到时用网址里的 `?layout=`。 */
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
});
const selection = new Selection(compositor);
const clipboard = new Clipboard(selection);
const textInputs = new TextInputs(compositor);
const targets: TextTarget[] = [textInputs];
if (compositor.desktop) targets.push(new RemoteIme(compositor, webSocketURL("ime"), keyboardLayout));
const ime = new Ime(compositor, document.querySelector("textarea")!, targets);
const input = new Input(compositor, canvas, selection, textInputs, ime);
clipboard.onPaste = () => input.paste(keyboardLayout === "dvorak" ? "Period" : "KeyV");
new ResizeObserver(() => compositor.resize()).observe(canvas);
// 拖到缩放比例不同的显示器上时，网页大小不变，要另外监听。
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

// 从按键到新画面画出来的时间，和收到的数据量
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
  status.textContent = `按键到画面 ${recent[recent.length >> 1].toFixed(0)} ms，已收 ${(stats.bytes / 1e6).toFixed(1)} MB`;
};

const socket = new WebSocket(webSocketURL("connect"));
socket.binaryType = "arraybuffer";
const links = new Map<number, { waypipe: Waypipe; client: Client }>();

// 每条消息是 4 字节的连接号加数据，没有数据表示连接关闭；连接号为 0 的是控制消息。见 src/links.rs。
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
socket.onopen = () => (status.textContent = "正在启动远端程序…");
socket.onclose = () => {
  if (compositor.desktop && shown) return reconnect(); // 从没显示过的，留着出错的原因
  status.textContent += "\n连接已断开";
};

/** 睡眠、手机切到后台或换网络时连接会断，重新打开网页就能接着用。 */
async function reconnect() {
  status.textContent = "连接已断开，正在重新连接…";
  for (;;) {
    await new Promise((resolve) => setTimeout(resolve, 1000));
    if (document.hidden) continue;
    // 先确认连得上，不然刷新后只剩浏览器的错误页。登录过期时会得到跳转，也要刷新。
    const reply = await fetch(location.href, { redirect: "manual", signal: AbortSignal.timeout(5000) }).catch(() => null);
    if (reply?.ok || reply?.type === "opaqueredirect") return location.reload();
  }
}
Object.assign(window, { compositor, stats }); // 调试用
