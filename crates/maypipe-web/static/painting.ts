// One surface's picture: draws the server's updates in order, see src/screen.rs. Video has to be
// decoded by the browser, and later updates wait for it; otherwise old content would cover the new.
import type { Renderer, Texture } from "./renderer.ts";
import { decompress, type Update } from "./waypipe.ts";

const CODEC: VideoDecoderConfig = {
  codec: "avc1.640033", // High profile, level 5.1, enough for 4096×2304
  optimizeForLatency: true,
  // Only the matrix is converted, not the transfer curve, so that colors match the lossless
  // picture
  colorSpace: { matrix: "bt709", primaries: "bt709", transfer: "iec61966-2-1", fullRange: false },
};

/**
 * With no output for this long the decoder is considered broken; otherwise later updates would wait
 * forever.
 */
const STUCK = 2000;

/** Not available on unencrypted (HTTP) pages or in old browsers. */
export async function canPlayVideo() {
  if (!globalThis.VideoDecoder) return false;
  const answer = await VideoDecoder.isConfigSupported(CODEC).catch(() => null);
  return answer?.supported === true;
}

export interface Events {
  /** An update is done with, whether drawn or dropped */
  shown(): void;
  changed(): void;
  videoFailed(error: unknown): void;
}

export class Painting {
  renderer: Renderer;
  events: Events;
  texture: Texture | null = null;
  private waiting: { update: Update; frame?: VideoFrame }[] = [];
  private decoder: VideoDecoder | null = null;
  private timer = 0;

  constructor(renderer: Renderer, events: Events) {
    this.renderer = renderer;
    this.events = events;
  }

  receive(update: Update) {
    const { texture } = this;
    const { width, height, opaque } = update;
    if (texture?.width !== width || texture.height !== height || texture.opaque !== opaque) {
      this.clear();
      this.texture = this.renderer.create(width, height, opaque);
    }
    this.waiting.push({ update });
    if (update.video) this.decode(update);
    this.paint();
  }

  clear() {
    this.stop();
    this.renderer.remove(this.texture);
    this.texture = null;
  }

  /**
   * A GPU reset loses all textures. Start with an empty one and wait for the server to send the
   * content again.
   */
  restore() {
    this.stop();
    const { width, height, opaque } = this.texture!;
    this.texture = this.renderer.create(width, height, opaque);
  }

  /** Drops what has not been drawn yet. */
  private stop() {
    clearTimeout(this.timer);
    if (this.decoder && this.decoder.state !== "closed") this.decoder.close();
    this.decoder = null;
    for (const { frame } of this.waiting.splice(0)) {
      frame?.close();
      this.events.shown();
    }
  }

  private decode({ key, data }: Update) {
    try {
      if (key) this.start();
      // After a reset a few frames that continue the old picture still arrive; they cannot be
      // decoded and are not needed.
      if (!this.decoder) {
        this.waiting.pop();
        return this.events.shown();
      }
      this.decoder.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp: 0, data }));
    } catch (error) {
      this.fail(error);
    }
  }

  private start() {
    if (this.decoder?.state === "configured") this.decoder.close();
    const decoder: VideoDecoder = new VideoDecoder({
      output: (frame) => {
        const next = this.waiting.find((item) => item.update.video && !item.frame);
        if (decoder !== this.decoder || !next) return frame.close();
        next.frame = frame;
        this.paint();
      },
      error: (error) => decoder === this.decoder && this.fail(error),
    });
    decoder.configure(CODEC);
    this.decoder = decoder;
  }

  private fail(error: unknown) {
    this.stop();
    this.events.videoFailed(error);
  }

  private paint() {
    clearTimeout(this.timer);
    for (let next; (next = this.waiting[0]); ) {
      const { update, frame } = next;
      if (update.video && !frame) {
        this.timer = setTimeout(() => this.fail(new Error("the decoder produced nothing for too long")), STUCK) as unknown as number;
        return;
      }
      this.waiting.shift();
      if (frame) {
        this.renderer.paintVideo(this.texture!, frame, update.rects);
        frame.close();
      } else {
        const length = update.rects.reduce((sum, [, , width, height]) => sum + width * height * 4, 0);
        this.renderer.upload(this.texture!, decompress(update.data, length), update.rects);
      }
      this.events.shown();
      this.events.changed();
    }
  }
}
