// Draws all surfaces onto one canvas with WebGL. Each surface has a texture, and only changed parts
// are updated.
import { tr } from "./i18n.ts";

const VERTEX = `#version 300 es
uniform vec4 area; // position and size on the canvas, from 0 to 1
out vec2 point;
void main() {
  point = vec2(gl_VertexID & 1, gl_VertexID >> 1);
  vec2 at = area.xy + point * area.zw;
  gl_Position = vec4(at.x * 2.0 - 1.0, 1.0 - at.y * 2.0, 0, 1);
}`;
// Wayland pixels are BGRA in memory, with premultiplied alpha.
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

// Draws a video frame into a texture, pixel for pixel.
const VIDEO = `#version 300 es
precision highp float;
uniform sampler2D image;
out vec4 color;
void main() {
  color = vec4(texelFetch(image, ivec2(gl_FragCoord.xy), 0).bgr, 1);
}`;

export type Rect = [x: number, y: number, width: number, height: number];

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
  /** The program that draws windows, and its parameters */
  program!: WebGLProgram;
  area: WebGLUniformLocation | null = null;
  opaque: WebGLUniformLocation | null = null;
  /** The program that draws video, its parameters, and the texture that holds the frame */
  videoProgram!: WebGLProgram;
  videoArea: WebGLUniformLocation | null = null;
  video!: WebGLTexture;
  onRestore = () => {};

  constructor(canvas: HTMLCanvasElement) {
    this.canvas = canvas;
    const gl = canvas.getContext("webgl2", { alpha: false, antialias: false });
    if (!gl) throw new Error(tr("This browser does not support WebGL 2", "浏览器不支持 WebGL 2"));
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
    this.program = this.compile(FRAGMENT);
    this.area = gl.getUniformLocation(this.program, "area");
    this.opaque = gl.getUniformLocation(this.program, "opaque");
    this.videoProgram = this.compile(VIDEO);
    this.videoArea = gl.getUniformLocation(this.videoProgram, "area");
    this.video = this.createTexture();
    gl.blendFunc(gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
    gl.clearColor(0.13, 0.14, 0.17, 1);
  }

  private compile(fragment: string) {
    const { gl } = this;
    const program = gl.createProgram();
    for (const [type, source] of [[gl.VERTEX_SHADER, VERTEX], [gl.FRAGMENT_SHADER, fragment]] as const) {
      const shader = gl.createShader(type)!;
      gl.shaderSource(shader, source);
      gl.compileShader(shader);
      gl.attachShader(program, shader);
    }
    gl.linkProgram(program);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(program) ?? "");
    return program;
  }

  private createTexture() {
    const { gl } = this;
    const handle = gl.createTexture();
    gl.bindTexture(gl.TEXTURE_2D, handle);
    for (const name of [gl.TEXTURE_MIN_FILTER, gl.TEXTURE_MAG_FILTER]) gl.texParameteri(gl.TEXTURE_2D, name, gl.LINEAR);
    for (const name of [gl.TEXTURE_WRAP_S, gl.TEXTURE_WRAP_T]) gl.texParameteri(gl.TEXTURE_2D, name, gl.CLAMP_TO_EDGE);
    return handle;
  }

  create(width: number, height: number, opaque: boolean): Texture {
    const { gl } = this;
    const handle = this.createTexture();
    gl.texStorage2D(gl.TEXTURE_2D, 1, gl.RGBA8, width, height);
    return { handle, width, height, opaque };
  }

  /** `pixels` holds the content of each of `rects` in turn. */
  upload({ handle }: Texture, pixels: Uint8Array, rects: Rect[]) {
    const { gl } = this;
    gl.bindTexture(gl.TEXTURE_2D, handle);
    let at = 0;
    for (const [x, y, width, height] of rects) {
      gl.texSubImage2D(gl.TEXTURE_2D, 0, x, y, width, height, gl.RGBA, gl.UNSIGNED_BYTE, pixels, at);
      at += width * height * 4;
    }
  }

  /** Draws the `rects` parts of the video frame to the same places in the texture. */
  paintVideo({ handle, width, height }: Texture, frame: VideoFrame, rects: Rect[]) {
    const { gl } = this;
    gl.bindTexture(gl.TEXTURE_2D, this.video);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, frame);
    const framebuffer = gl.createFramebuffer();
    gl.bindFramebuffer(gl.FRAMEBUFFER, framebuffer);
    gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, handle, 0);
    gl.viewport(0, 0, width, height);
    gl.useProgram(this.videoProgram);
    gl.uniform4f(this.videoArea, 0, 0, 1, 1);
    gl.disable(gl.BLEND);
    gl.enable(gl.SCISSOR_TEST);
    for (const rect of rects) {
      gl.scissor(...rect);
      gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
    }
    gl.disable(gl.SCISSOR_TEST);
    gl.deleteFramebuffer(framebuffer); // also switches back to drawing on the canvas
  }

  remove(texture: Texture | null) {
    if (texture) this.gl.deleteTexture(texture.handle);
  }

  /** Reads back all of a texture's pixels, in the format used for uploading. */
  read({ handle, width, height }: Texture) {
    const { gl } = this;
    const pixels = new Uint8Array(width * height * 4);
    const framebuffer = gl.createFramebuffer();
    gl.bindFramebuffer(gl.FRAMEBUFFER, framebuffer);
    gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, handle, 0);
    gl.readPixels(0, 0, width, height, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
    gl.deleteFramebuffer(framebuffer); // also switches back to drawing on the canvas
    return pixels;
  }

  /**
   * `layers` run from bottom to top, with positions and sizes in the same units as `width` and
   * `height`.
   */
  draw(layers: Layer[], width: number, height: number) {
    const { gl, canvas } = this;
    gl.viewport(0, 0, canvas.width, canvas.height);
    gl.useProgram(this.program);
    gl.enable(gl.BLEND);
    gl.clear(gl.COLOR_BUFFER_BIT);
    for (const { texture, x, y, w, h } of layers) {
      gl.bindTexture(gl.TEXTURE_2D, texture.handle);
      gl.uniform4f(this.area, x / width, y / height, w / width, h / height);
      gl.uniform1i(this.opaque, texture.opaque ? 1 : 0);
      gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
    }
  }
}
