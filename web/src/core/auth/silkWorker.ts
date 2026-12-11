// Web Worker rendering frames of the login silk (CPU path, no WebGL) off the
// main thread. Model: ./silkModel.ts (CPU twin of the shader in
// ./LoginAnimationGL.tsx).

import { SilkRenderer, type SilkParams } from './silkModel'

export interface SilkFrameRequest {
  w: number
  h: number
  t: number
  params: SilkParams
  layers: number
  /** A recycled pixel buffer (transferred), reused when large enough. */
  buf?: ArrayBuffer
}

export interface SilkFrameResult {
  w: number
  h: number
  buf: ArrayBuffer
  /** Time spent rendering this frame, in milliseconds. */
  ms: number
}

const renderer = new SilkRenderer()

self.onmessage = (e: MessageEvent<SilkFrameRequest>) => {
  const { w, h, t, params, layers } = e.data
  const size = w * h * 4
  const buf = e.data.buf && e.data.buf.byteLength === size ? e.data.buf : new ArrayBuffer(size)
  const t0 = performance.now()
  renderer.render(new Uint8ClampedArray(buf), w, h, t, params, layers)
  const result: SilkFrameResult = { w, h, buf, ms: performance.now() - t0 }
  ;(self as unknown as Worker).postMessage(result, [buf])
}
