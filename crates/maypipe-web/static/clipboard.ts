// 和浏览器所在电脑的剪贴板同步，支持文本和 PNG 图片。除了 Cmd+V，只有 HTTPS 或本机网址才能用。
//
// 远端复制时立刻写进来。反过来，浏览器不会通知剪贴板变了，所以在切回网页时检查；
// 这要用户授权，目前只有 Chromium 允许网页这样读取。其他浏览器要用户按 Cmd+V，才把内容交给网页。
import { PNG, TEXT, type Content, type Selection } from "./selection.ts";
import { bytesOf } from "./waypipe.ts";

/** 浏览器里的类型不写编码。 */
const BROWSER_TYPES = { [TEXT]: "text/plain", [PNG]: PNG };

/** 桌面里剪贴板和按键走不同的通道，按键会先到，粘贴出旧内容；实测 50 毫秒就够。 */
const PASTE_DELAY = 100;

export class Clipboard {
  selection: Selection;
  /** 两边上次一致时，电脑上的内容 */
  synced = "";
  /** 浏览器要等用户操作网页时才准写入的内容 */
  waiting: Content | null = null;
  asked = false;
  /** 用户按了 Cmd+V，内容已经提供给远端 */
  onPaste: () => void = () => {};

  constructor(selection: Selection) {
    this.selection = selection;
    addEventListener("paste", (event) => {
      event.preventDefault();
      if (event.clipboardData) void this.paste(event.clipboardData);
    });
    if (!navigator.clipboard) return;
    selection.onCopy = (content) => void this.write(content);
    addEventListener("focus", () => this.read());
    addEventListener("blur", () => (this.waiting = null)); // 回来时电脑上可能已经有新内容，不能盖掉
    for (const name of ["pointerdown", "keydown"]) addEventListener(name, () => void this.userActed(), { capture: true });
    void this.read();
  }

  async paste(data: DataTransfer) {
    // 事件结束后就读不到了，所以要在 await 之前取出来
    const text = data.getData("text/plain");
    const image = [...data.files].find(({ type }) => type === PNG);
    const contents: Content[] = [];
    if (text) contents.push({ mime: TEXT, bytes: new TextEncoder().encode(text) });
    if (image) contents.push({ mime: PNG, bytes: await bytesOf(image) });
    if (!contents.length) return;
    if (this.offer(contents)) await new Promise((done) => setTimeout(done, PASTE_DELAY));
    this.onPaste();
  }

  async permission() {
    try {
      return (await navigator.permissions.query({ name: "clipboard-read" as PermissionName })).state;
    } catch {
      return "denied"; // 浏览器不支持
    }
  }

  async userActed() {
    const { waiting, asked } = this;
    this.asked = true;
    if (waiting) await this.write(waiting); // 先写再读，否则会读到旧内容，把刚复制的换掉
    if (!asked) await this.read(true); // 还没授权的话，浏览器会询问
  }

  async write(content: Content) {
    this.waiting = null;
    const { version } = this.selection;
    const type = content.mime === TEXT ? "text/plain" : PNG;
    try {
      // 直接交出还没转换好的图片：有的浏览器只准在用户操作的当时调用 write
      const blob = toBlob(content, type).then((blob) => {
        if (version !== this.selection.version) throw new Error("转换时又复制了别的");
        return blob;
      });
      await navigator.clipboard.write([new ClipboardItem({ [type]: blob })]);
    } catch (err) {
      console.debug("没有写入剪贴板", err);
      const refused = err instanceof DOMException && err.name === "NotAllowedError";
      if (refused && document.hasFocus() && version === this.selection.version) this.waiting = content;
      return;
    }
    await this.read(false, true);
  }

  /** 电脑上的内容变了就提供给远端。`written` 表示刚把远端的内容写进去，只要记住它。 */
  async read(ask = false, written = false) {
    const { version } = this.selection;
    const permission = await this.permission();
    if (permission === "denied" || (permission === "prompt" && !ask)) return;
    try {
      const current = await contents();
      const found = await digest(current);
      // 读的时候远端又复制了，以远端的为准
      if (found === this.synced || version !== this.selection.version) return;
      this.synced = found;
      if (!written) this.offer(current);
    } catch (err) {
      console.debug("没有读到剪贴板", err);
    }
  }

  /** 返回是否换了内容。 */
  offer(contents: Content[]) {
    const text = textOf(contents);
    // 就是远端复制的，不用换，它那边可能还有别的格式
    if (text !== undefined && text === textOf(this.selection.contents)) return false;
    // 电脑上清空了，远端也不留从电脑来的内容；但远端自己复制的不动
    if (!contents.length && this.selection.source) return false;
    this.selection.replace(null, contents);
    return true;
  }
}

function textOf(contents: Content[]) {
  const content = contents.find(({ mime }) => mime === TEXT);
  return content && new TextDecoder().decode(content.bytes);
}

async function contents() {
  const found: Content[] = [];
  for (const item of await navigator.clipboard.read()) {
    for (const [mime, type] of Object.entries(BROWSER_TYPES)) {
      if (item.types.includes(type)) found.push({ mime, bytes: await bytesOf(await item.getType(type)) });
    }
  }
  return found;
}

/** 写进去的图片会被浏览器重新编码，所以比较的都是读出来的内容。 */
async function digest(contents: Content[]) {
  const hash = await crypto.subtle.digest("SHA-256", await new Blob(contents.flatMap(({ mime, bytes }) => [mime, bytes])).arrayBuffer());
  return new Uint8Array(hash).join();
}

async function toBlob({ mime, bytes }: Content, type: string) {
  const blob = new Blob([bytes], { type: mime === TEXT ? type : mime });
  if (blob.type === type) return blob;
  const image = await createImageBitmap(blob);
  const canvas = new OffscreenCanvas(image.width, image.height);
  canvas.getContext("2d")!.drawImage(image, 0, 0);
  return canvas.convertToBlob({ type });
}
