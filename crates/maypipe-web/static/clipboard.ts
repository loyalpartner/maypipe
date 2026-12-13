// Syncs text and PNG images with the clipboard of the computer running the browser. Apart from
// Cmd+V, this only works over HTTPS or on a local address.
//
// Remote copies are written right away. In the other direction browsers do not report clipboard
// changes, so check when the user returns to the page. That needs permission, and only Chromium
// lets pages read this way; in other browsers the page only gets the content when the user presses
// Cmd+V.
import { PNG, TEXT, type Content, type Selection } from "./selection.ts";
import { bytesOf } from "./waypipe.ts";

/** The browser's type has no charset. */
const BROWSER_TYPES = { [TEXT]: "text/plain", [PNG]: PNG };

/**
 * In a desktop the clipboard and keys take different routes, and the key arrives first and pastes
 * the old content. 50 ms proved to be enough.
 */
const PASTE_DELAY = 100;

export class Clipboard {
  selection: Selection;
  /** What the computer had when both sides last agreed */
  synced = "";
  /** Content the browser will only let us write once the user interacts with the page */
  waiting: Content | null = null;
  asked = false;
  /** The user pressed Cmd+V and the remote side has been offered the content */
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
    // the computer may have new content by the time the user returns; do not overwrite it
    addEventListener("blur", () => (this.waiting = null));
    for (const name of ["pointerdown", "keydown"]) addEventListener(name, () => void this.userActed(), { capture: true });
    void this.read();
  }

  async paste(data: DataTransfer) {
    // It cannot be read after the event ends, so take it out before any await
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
      return "denied"; // not supported by the browser
    }
  }

  async userActed() {
    const { waiting, asked } = this;
    this.asked = true;
    // write before reading, or the old content would be read and replace what was just copied
    if (waiting) await this.write(waiting);
    if (!asked) await this.read(true); // the browser asks if permission has not been granted yet
  }

  async write(content: Content) {
    this.waiting = null;
    const { version } = this.selection;
    const type = content.mime === TEXT ? "text/plain" : PNG;
    try {
      // Hand over the image before it has been converted: some browsers only allow write during the
      // user's action
      const blob = toBlob(content, type).then((blob) => {
        if (version !== this.selection.version) throw new Error("something else was copied during conversion");
        return blob;
      });
      await navigator.clipboard.write([new ClipboardItem({ [type]: blob })]);
    } catch (err) {
      console.debug("clipboard not written", err);
      const refused = err instanceof DOMException && err.name === "NotAllowedError";
      if (refused && document.hasFocus() && version === this.selection.version) this.waiting = content;
      return;
    }
    await this.read(false, true);
  }

  /**
   * Offers the computer's content to the remote side if it changed. `written` means remote content
   * has just been written there, so only remember it.
   */
  async read(ask = false, written = false) {
    const { version } = this.selection;
    const permission = await this.permission();
    if (permission === "denied" || (permission === "prompt" && !ask)) return;
    try {
      const current = await contents();
      const found = await digest(current);
      // Something was copied remotely while reading; that wins
      if (found === this.synced || version !== this.selection.version) return;
      this.synced = found;
      if (!written) this.offer(current);
    } catch (err) {
      console.debug("clipboard not read", err);
    }
  }

  /** Returns whether the content was replaced. */
  offer(contents: Content[]) {
    const text = textOf(contents);
    // This is what was copied remotely. Leave it, as the remote side may have more formats
    if (text !== undefined && text === textOf(this.selection.contents)) return false;
    // The computer's clipboard was cleared, so the remote side drops what came from it, but keeps
    // its own copies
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

/** Browsers re-encode images on writing, so always compare what was read back. */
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
