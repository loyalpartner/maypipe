// 用 WebGL 把各个 surface 画到同一块画布上。每个 surface 一张贴图，只上传变化的部分。

import type { File } from "./waypipe.ts";

const VERTEX = `#version 300 es
uniform vec4 area; // 在画布上的位置和大小，0 到 1
out vec2 point;
void main() {
  point = vec2(gl_VertexID & 1, gl_VertexID >> 1);
  vec2 at = area.xy + point * area.zw;
  gl_Position = vec4(at.x * 2.0 - 1.0, 1.0 - at.y * 2.0, 0, 1);
}`;
// Wayland 的像素在内存里是 BGRA，颜色已乘过透明度。
const FRAGMENT = `#version 300 es
precision mediump float;
uniform sampler2D image;
uniform bool opaque;
in vec2 point;
out vec4 color;
void main() {
  vec4 pixel = texture(image, point).bgra;
  color = opaque ? vec4(pixel.rgb, 1) : pixel;
}`;

export type Rect = [x: number, y: number, width: number, height: number];

/** 共享内存里的一幅画面。 */
export interface Picture {
  pool: { file: File };
  offset: number;
  width: number;
  height: number;
  stride: number;
  opaque: boolean;
}

export interface Texture {
  handle: WebGLTexture;
  width: number;
  height: number;
  opaque: boolean;
}

export interface Layer {
  texture: Texture;
  x: number;
  y: number;
  w: number;
  h: number;
}

export class Renderer {
  canvas: HTMLCanvasElement;
  gl: WebGL2RenderingContext;
  area: WebGLUniformLocation | null = null;
  opaque: WebGLUniformLocation | null = null;
  onRestore = () => {};

  constructor(canvas: HTMLCanvasElement) {
    this.canvas = canvas;
    const gl = canvas.getContext("webgl2", { alpha: false, antialias: false });
    if (!gl) throw new Error("浏览器不支持 WebGL 2");
    this.gl = gl;
    canvas.addEventListener("webglcontextlost", (event) => event.preventDefault());
    canvas.addEventListener("webglcontextrestored", () => {
      this.setup();
      this.onRestore();
    });
    this.setup();
  }

  setup() {
    const { gl } = this;
    const program = gl.createProgram();
    for (const [type, source] of [[gl.VERTEX_SHADER, VERTEX], [gl.FRAGMENT_SHADER, FRAGMENT]] as const) {
      const shader = gl.createShader(type)!;
      gl.shaderSource(shader, source);
      gl.compileShader(shader);
      gl.attachShader(program, shader);
    }
    gl.linkProgram(program);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(program) ?? "");
    gl.useProgram(program);
    this.area = gl.getUniformLocation(program, "area");
    this.opaque = gl.getUniformLocation(program, "opaque");
    gl.enable(gl.BLEND);
    gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
    gl.clearColor(0.13, 0.14, 0.17, 1);
  }

  /** 上传 `buffer` 中 `rects` 的部分，返回贴图；大小变了就整张重传。 */
  upload(texture: Texture | null, buffer: Picture, rects: Rect[]): Texture {
    const { gl } = this;
    const { width, height, stride, offset, pool } = buffer;
    if (texture?.width !== width || texture?.height !== height) {
      if (texture) gl.deleteTexture(texture.handle);
      texture = { handle: gl.createTexture(), width, height, opaque: buffer.opaque };
      gl.bindTexture(gl.TEXTURE_2D, texture.handle);
      for (const name of [gl.TEXTURE_MIN_FILTER, gl.TEXTURE_MAG_FILTER]) gl.texParameteri(gl.TEXTURE_2D, name, gl.LINEAR);
      for (const name of [gl.TEXTURE_WRAP_S, gl.TEXTURE_WRAP_T]) gl.texParameteri(gl.TEXTURE_2D, name, gl.CLAMP_TO_EDGE);
      gl.texStorage2D(gl.TEXTURE_2D, 1, gl.RGBA8, width, height);
      rects = [[0, 0, width, height]];
    }
    gl.bindTexture(gl.TEXTURE_2D, texture.handle);
    gl.pixelStorei(gl.UNPACK_ROW_LENGTH, stride / 4);
    for (let [x, y, w, h] of rects) {
      const right = Math.min(x + w, width), bottom = Math.min(y + h, height);
      x = Math.max(x, 0);
      y = Math.max(y, 0);
      if (right <= x || bottom <= y) continue;
      const start = offset + y * stride + x * 4;
      const pixels = pool.file.bytes.subarray(start, offset + (bottom - 1) * stride + right * 4);
      gl.texSubImage2D(gl.TEXTURE_2D, 0, x, y, right - x, bottom - y, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
    }
    texture.opaque = buffer.opaque;
    return texture;
  }

  remove(texture: Texture | null) {
    if (texture) this.gl.deleteTexture(texture.handle);
  }

  /** 读回贴图的全部像素，格式同上传时。 */
  read({ handle, width, height }: Texture) {
    const { gl } = this;
    const pixels = new Uint8Array(width * height * 4);
    const framebuffer = gl.createFramebuffer();
    gl.bindFramebuffer(gl.FRAMEBUFFER, framebuffer);
    gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, handle, 0);
    gl.readPixels(0, 0, width, height, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
    gl.deleteFramebuffer(framebuffer); // 同时恢复成画到画布
    return pixels;
  }

  /** `layers` 从下到上，位置和大小的单位同 `width`、`height`。 */
  draw(layers: Layer[], width: number, height: number) {
    const { gl, canvas } = this;
    gl.viewport(0, 0, canvas.width, canvas.height);
    gl.clear(gl.COLOR_BUFFER_BIT);
    for (const { texture, x, y, w, h } of layers) {
      gl.bindTexture(gl.TEXTURE_2D, texture.handle);
      gl.uniform4f(this.area, x / width, y / height, w / width, h / height);
      gl.uniform1i(this.opaque, texture.opaque ? 1 : 0);
      gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
    }
  }
}
