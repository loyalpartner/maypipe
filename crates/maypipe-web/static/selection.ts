// The clipboard protocol (wl_data_device): copy and paste between programs, and exchange with the
// browser.
import type { Compositor } from "./compositor.ts";
import type { Client, Resource } from "./wayland.ts";

export const TEXT = "text/plain;charset=utf-8", PNG = "image/png";
// In order of preference. If both are present only the text is taken: it is probably a table or
// document, and the image just a preview.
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
  /** The program with keyboard focus, the only one that may paste */
  focus: Client | null = null;
  /** The program that copied something */
  source: Resource<"wl_data_source"> | null = null;
  /**
   * Content from the browser, or fetched from `source` so that it can still be pasted after that
   * program exits
   */
  contents: Content[] = [];
  /** How many times something has been copied */
  version = 0;
  /** The content copied by a program has been fetched */
  onCopy: (content: Content) => void = () => {};

  constructor(compositor: Compositor) {
    const { handlers } = compositor;
    compositor.onDisconnect = (client) => this.source?.client === client && this.lost();
    handlers.wl_data_device_manager = {
      create_data_source: (_, source) => (source.mimes = []),
      // Sent again when a program requests the clipboard after its window already has focus.
      get_data_device: (_, device) => device.client === this.focus && this.announce(),
    };
    handlers.wl_data_source = {
      offer: (source, mime) => source.mimes.push(mime),
      set_actions() {},
      destroy: (source) => source === this.source && this.lost(),
    };
    handlers.wl_data_device = {
      // Drag and drop is not supported yet, but the program must be told it ended or it would wait
      // forever.
      start_drag: (_, source) => source?.send("cancelled"),
      set_selection: ({ client }, source, serial) => {
        if (source === this.source) return;
        // Serial 0 means no user action was involved: a desktop offers its old content again every
        // time it connects.
        if (source && !serial && this.contents.length) {
          source.send("cancelled");
          this.announce();
        } else if (source) this.copied(source, serial > 0);
        // cleared on purpose, for example by a password manager
        else if (client === this.source?.client) this.replace(null, []);
      },
    };
    handlers.wl_data_offer = {
      accept() {},
      finish() {},
      set_actions() {},
      receive: ({ client }, mime, file) => this.read(mime, (bytes) => client.waypipe.fill(file, bytes)),
    };
  }

  /** Follows the keyboard focus. */
  setFocus(client: Client | null) {
    if (client === this.focus) return;
    this.focus = client;
    this.announce();
  }

  /** `byUser`: copied by the user, so the browser should get it. */
  copied(source: Resource<"wl_data_source">, byUser: boolean) {
    this.replace(source, []);
    const mime = [...TEXT_MIMES, ...IMAGE_MIMES].find((mime) => source.mimes.includes(mime));
    if (!mime) return;
    const { version } = this;
    source.send("send", mime, (bytes) => {
      if (!bytes.length || version !== this.version) return;
      const content = { mime: TEXT_MIMES.includes(mime) ? TEXT : mime, bytes };
      this.contents = [content];
      if (!this.source) this.announce(); // the program exited right after copying
      if (byUser) this.onCopy(content);
    });
  }

  /** The program that copied has exited; use what was fetched from it instead. */
  lost() {
    this.source = null;
    this.announce();
  }

  /** Switches to new content from a program or the browser. */
  replace(source: Resource<"wl_data_source"> | null, contents: Content[]) {
    this.source?.send("cancelled");
    Object.assign(this, { source, contents });
    this.version++;
    this.announce();
  }

  /** Tells the focused program what can be pasted now. */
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

  /** A program is pasting. */
  read(mime: string, done: (bytes: Uint8Array) => void) {
    if (this.source) return this.source.send("send", mime, done);
    const wanted = TEXT_MIMES.includes(mime) ? TEXT : mime;
    done(this.contents.find((content) => content.mime === wanted)?.bytes ?? new Uint8Array());
  }
}
