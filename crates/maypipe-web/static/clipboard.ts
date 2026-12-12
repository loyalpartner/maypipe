// 和浏览器所在电脑的剪贴板同步，支持文本和 PNG 图片。只有 HTTPS 或本机网址才能用。
//
// 远端复制时立刻写进来。反过来，浏览器不会通知剪贴板变了，所以在切回网页时检查；
// 这要用户授权，目前只有 Chromium 允许网页这样读取。
import { PNG, TEXT, type Content, type Selection } from "./selection.ts";

/** 浏览器里的类型不写编码。 */
const BROWSER_TYPES = { [TEXT]: "text/plain", [PNG]: PNG };

export class Clipboard {
  selection: Selection;
  /** 两边上次一致时，电脑上的内容 */
  synced = "";
  /** 浏览器要等用户操作网页时才准写入的内容 */
  waiting: Content | null = null;
  asked = false;

  constructor(selection: Selection) {
    this.selection = selection;
    if (!navigator.clipboard) return;
    selection.onCopy = (content) => void this.write(content);
    addEventListener("focus", () => this.read());
    addEventListener("blur", () => (this.waiting = null)); // 回来时电脑上可能已经有新内容，不能盖掉
    for (const name of ["pointerdown", "keydown"]) addEventListener(name, () => this.userActed(), { capture: true });
    void this.read();
  }

  async permission() {
    try {
      return (await navigator.permissions.query({ name: "clipboard-read" as PermissionName })).state;
    } catch {
      return "denied"; // 浏览器不支持
    }
  }

  userActed() {
    if (this.waiting) void this.write(this.waiting);
    if (this.asked) return;
    this.asked = true;
    void this.read(true); // 还没授权的话，浏览器会询问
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
      if ((await this.permission()) === "granted") this.synced = await digest(await contents());
    } catch (err) {
      console.debug("没有写入剪贴板", err);
      if (document.hasFocus() && version === this.selection.version) this.waiting = content;
    }
  }

  /** 电脑上的内容变了就提供给远端。 */
  async read(ask = false) {
    const { version } = this.selection;
    const permission = await this.permission();
    if (permission === "denied" || (permission === "prompt" && !ask)) return;
    try {
      const current = await contents();
      const found = await digest(current);
      // 读的时候远端又复制了，以远端的为准
      if (!current.length || found === this.synced || version !== this.selection.version) return;
      this.synced = found;
      this.selection.replace(null, current);
    } catch (err) {
      console.debug("没有读到剪贴板", err);
    }
  }
}

async function contents() {
  const found: Content[] = [];
  for (const item of await navigator.clipboard.read()) {
    for (const [mime, type] of Object.entries(BROWSER_TYPES)) {
      if (item.types.includes(type)) found.push({ mime, bytes: await (await item.getType(type)).bytes() });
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
