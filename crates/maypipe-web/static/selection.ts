// 剪贴板协议（wl_data_device）：程序之间复制粘贴，以及和浏览器交换内容。
import type { Compositor } from "./compositor.ts";
import type { Client, Resource } from "./wayland.ts";

export const TEXT = "text/plain;charset=utf-8", PNG = "image/png";
// 按优先顺序排列。两者都有时只取文本：多半是表格、文档之类，图片只是它的预览。
const TEXT_MIMES = [TEXT, "UTF8_STRING", "text/plain"];
const IMAGE_MIMES = [PNG, "image/jpeg", "image/webp", "image/bmp"];

export interface Content {
  mime: string;
  bytes: Uint8Array<ArrayBuffer>;
}

declare module "./wayland.ts" {
  interface State {
    wl_data_source: { mimes: string[] };
    wl_data_device: { announced: boolean };
  }
}

export class Selection {
  /** 有键盘焦点的程序，只有它能粘贴 */
  focus: Client | null = null;
  /** 复制了内容的程序 */
  source: Resource<"wl_data_source"> | null = null;
  /** 来自浏览器的内容；或者从 `source` 取回的，它退出后还能粘贴 */
  contents: Content[] = [];
  /** 一共复制过几次 */
  version = 0;
  /** 取到了程序复制的内容 */
  onCopy: (content: Content) => void = () => {};

  constructor(compositor: Compositor) {
    const { handlers } = compositor;
    compositor.onDisconnect = (client) => this.source?.client === client && this.lost();
    handlers.wl_data_device_manager = {
      create_data_source: (_, source) => (source.mimes = []),
      // 窗口先得到焦点、程序后取剪贴板时，补发一次。
      get_data_device: (_, device) => device.client === this.focus && this.announce(),
    };
    handlers.wl_data_source = {
      offer: (source, mime) => source.mimes.push(mime),
      set_actions() {},
      destroy: (source) => source === this.source && this.lost(),
    };
    handlers.wl_data_device = {
      // 还不支持拖放，但要告诉程序已经结束，不然它会一直等。
      start_drag: (_, source) => source?.send("cancelled"),
      set_selection: ({ client }, source, serial) => {
        if (source === this.source) return;
        // 序号 0 表示不是用户操作引起的：桌面每次连上都会重新拿出以前复制的内容。
        if (source && !serial && this.contents.length) {
          source.send("cancelled");
          this.announce();
        } else if (source) this.copied(source, serial > 0);
        else if (client === this.source?.client) this.replace(null, []); // 主动清空，例如密码管理器
      },
    };
    handlers.wl_data_offer = {
      accept() {},
      finish() {},
      set_actions() {},
      receive: ({ client }, mime, file) => this.read(mime, (bytes) => client.waypipe.fill(file, bytes)),
    };
  }

  /** 跟随键盘焦点。 */
  setFocus(client: Client | null) {
    if (client === this.focus) return;
    this.focus = client;
    this.announce();
  }

  /** `byUser`：是用户复制的，要交给浏览器。 */
  copied(source: Resource<"wl_data_source">, byUser: boolean) {
    this.replace(source, []);
    const mime = [...TEXT_MIMES, ...IMAGE_MIMES].find((mime) => source.mimes.includes(mime));
    if (!mime) return;
    const { version } = this;
    source.send("send", mime, (bytes) => {
      if (!bytes.length || version !== this.version) return;
      const content = { mime: TEXT_MIMES.includes(mime) ? TEXT : mime, bytes };
      this.contents = [content];
      if (!this.source) this.announce(); // 程序复制完就退出了
      if (byUser) this.onCopy(content);
    });
  }

  /** 复制的程序退出了，改用从它那里取回的内容。 */
  lost() {
    this.source = null;
    this.announce();
  }

  /** 换成新的内容，来自程序或浏览器。 */
  replace(source: Resource<"wl_data_source"> | null, contents: Content[]) {
    this.source?.send("cancelled");
    Object.assign(this, { source, contents });
    this.version++;
    this.announce();
  }

  /** 告诉有焦点的程序现在能粘贴什么。 */
  announce() {
    const mimes = this.source?.mimes ?? this.contents.flatMap(({ mime }) => (mime === TEXT ? TEXT_MIMES : [mime]));
    for (const device of this.focus?.all("wl_data_device") ?? []) {
      if (!mimes.length) {
        if (device.announced) device.send("selection", null);
      } else {
        const offer = device.client.create("wl_data_offer", device.version);
        device.send("data_offer", offer.id);
        for (const mime of mimes) offer.send("offer", mime);
        device.send("selection", offer);
      }
      device.announced = mimes.length > 0;
    }
  }

  /** 有程序粘贴。 */
  read(mime: string, done: (bytes: Uint8Array) => void) {
    if (this.source) return this.source.send("send", mime, done);
    const wanted = TEXT_MIMES.includes(mime) ? TEXT : mime;
    done(this.contents.find((content) => content.mime === wanted)?.bytes ?? new Uint8Array());
  }
}
