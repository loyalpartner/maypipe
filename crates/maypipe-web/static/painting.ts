// 一个 surface 的画面：按顺序画上服务端发来的更新，见 src/screen.rs。
// 视频要等浏览器解码，它后面的更新也跟着等，不然旧的会盖住新的。
import type { Renderer, Texture } from "./renderer.ts";
import { decompress, type Update } from "./waypipe.ts";

const CODEC: VideoDecoderConfig = {
  codec: "avc1.640033", // High，5.1 级，够 4096×2304
  optimizeForLatency: true,
  // 颜色只做矩阵换算，不改变亮度曲线，这样和无损的画面一致
  colorSpace: { matrix: "bt709", primaries: "bt709", transfer: "iec61966-2-1", fullRange: false },
};

/** 这么久没有解出来，就当作解码器坏了；不然后面的更新会一直等下去。 */
const STUCK = 2000;

/** 没有加密的网页（HTTP）和旧的浏览器不支持。 */
export async function canPlayVideo() {
  if (!globalThis.VideoDecoder) return false;
  const answer = await VideoDecoder.isConfigSupported(CODEC).catch(() => null);
  return answer?.supported === true;
}

export interface Events {
  /** 处理完一份更新，画上了或者不要了 */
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

  /** 显卡重置后贴图全部丢失，换一张空的，等服务端重新发内容。 */
  restore() {
    this.stop();
    const { width, height, opaque } = this.texture!;
    this.texture = this.renderer.create(width, height, opaque);
  }

  /** 丢掉还没画的。 */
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
      // 重置后，还会收到几帧接着以前画面的，解不了，也用不上。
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
        this.timer = setTimeout(() => this.fail(new Error("太久没有解出画面")), STUCK) as unknown as number;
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
