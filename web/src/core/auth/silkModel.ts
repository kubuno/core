// CPU twin of the login "silk" fragment shader.
//
// SOURCE OF TRUTH: the GLSL `FRAG` constant in ./LoginAnimationGL.tsx. This
// module reproduces it line for line (same constants, same surf(), same depth
// integration with adaptive smoothing, same tone-map, background, halo and
// vignette) so that browsers without WebGL (see ./LoginAnimation3D.tsx and
// ./silkWorker.ts) draw the same picture. Any change to FRAG must be mirrored
// here, and silkModel.test.ts updated.
//
// Coordinates follow the shader: x = uv.x in [0, 1] left to right, y = 1 - uv.y
// in [0, 1] TOP-DOWN (the shader derives uv from gl_FragCoord, whose origin is
// the bottom-left corner). The vignette uses uv, which is symmetric about the
// centre, so it can be evaluated with (x, y) directly.

/** Shader uniforms (minus resolution and time). Matches `AnimParams` fields. */
export interface SilkParams {
  shift: number
  sigma: number
  gain: number
  amp: number
  tilt: number
  nonUniform: number
}

export const TAU = 6.2831853
/** Depth layers integrated per pixel by the shader (`const int N = 80`). */
export const GL_LAYERS = 80

export const BG_TOP = [7 / 255, 16 / 255, 45 / 255] as const
export const BG_BOT = [2 / 255, 5 / 255, 14 / 255] as const
export const FILLC = [30 / 255, 100 / 255, 235 / 255] as const
export const EDGEC = [140 / 255, 195 / 255, 255 / 255] as const
const HALO = [40 / 255, 105 / 255, 230 / 255] as const

/**
 * Sheet height y(x, z) and its depth slope dy/dz, written into out[0], out[1].
 * Mirrors `vec2 surf(float x, float z)`.
 */
export function surf(x: number, z: number, t: number, p: SilkParams, out: Float64Array | number[]): void {
  let y = 0.58 + p.shift + p.tilt * (z - 0.5)
  let g = p.tilt
  const m1 = 0.5 + 0.5 * Math.sin(1.7 * x + 2.3 * z + 0.10 * t + 1.0)
  const m2 = 0.5 + 0.5 * Math.sin(2.6 * x - 1.9 * z + 0.13 * t + 4.0)
  const a1 = 0.145 * p.amp * mix(1.0, 0.25 + 0.75 * m1, p.nonUniform)
  const t1 = TAU * (0.62 * x + 0.85 * z) + 0.14 * t + 0.5
  y += a1 * Math.sin(t1); g += a1 * Math.cos(t1) * TAU * 0.85
  const a2 = 0.090 * p.amp * mix(1.0, 0.25 + 0.75 * m2, p.nonUniform)
  const t2 = TAU * (1.10 * x - 1.15 * z) - 0.11 * t + 2.1
  y += a2 * Math.sin(t2); g -= a2 * Math.cos(t2) * TAU * 1.15
  const a3 = 0.038 * p.amp
  const t3 = TAU * (1.75 * x + 1.60 * z) + 0.17 * t + 3.7
  y += a3 * Math.sin(t3); g += a3 * Math.cos(t3) * TAU * 1.60
  out[0] = y
  out[1] = g
}

function mix(a: number, b: number, k: number): number {
  return a + (b - a) * k
}

function smoothstep(e0: number, e1: number, v: number): number {
  const k = Math.min(1, Math.max(0, (v - e0) / (e1 - e0)))
  return k * k * (3 - 2 * k)
}

/** Projected optical density at one point, exactly as the shader's loop. */
export function densityAt(x: number, y: number, t: number, p: SilkParams, n = GL_LAYERS): number {
  const sg = [0, 0]
  const S = 2 * p.sigma * p.sigma
  const K = 0.55 / (n * n)
  let dens = 0
  for (let i = 0; i < n; i++) {
    surf(x, (i + 0.5) / n, t, p, sg)
    const dy = y - sg[0]
    const s2 = S + sg[1] * sg[1] * K
    dens += Math.exp(-dy * dy / s2) * Math.sqrt(S / s2)
  }
  return dens / n
}

/**
 * Background (gradient + halo) times the vignette factor, i.e. everything that
 * does not depend on time. Returns [r, g, b, vignette].
 */
export function baseAt(x: number, y: number): [number, number, number, number] {
  const hx = x - 0.70, hy = y - 0.36
  const halo = 0.09 * Math.max(0, 1 - Math.sqrt(hx * hx + hy * hy) / 0.5)
  const vx = x - 0.5, vy = y - 0.5
  const vig = 1 - 0.45 * smoothstep(0.35, 0.75, Math.sqrt(vx * vx + vy * vy))
  return [
    mix(BG_TOP[0], BG_BOT[0], y) + HALO[0] * halo,
    mix(BG_TOP[1], BG_BOT[1], y) + HALO[1] * halo,
    mix(BG_TOP[2], BG_BOT[2], y) + HALO[2] * halo,
    vig,
  ]
}

/** Final colour (0..1, before dither and 8-bit quantisation) for a density. */
export function shade(x: number, y: number, dens: number, gain: number): [number, number, number] {
  const [br, bg, bb, vig] = baseAt(x, y)
  const a = dens * gain
  const tc = Math.min(1, Math.max(0, (a - 0.25) / 1.6))
  const k = (1 - Math.exp(-a)) * 1.15
  return [
    Math.max(0, (br + mix(FILLC[0], EDGEC[0], tc) * k) * vig),
    Math.max(0, (bg + mix(FILLC[1], EDGEC[1], tc) * k) * vig),
    Math.max(0, (bb + mix(FILLC[2], EDGEC[2], tc) * k) * vig),
  ]
}

/** One shader pixel evaluated point-wise (reference path, used by tests). */
export function shadePixel(x: number, y: number, t: number, p: SilkParams, n = GL_LAYERS): [number, number, number] {
  return shade(x, y, densityAt(x, y, t, p, n), p.gain)
}

// erf, Abramowitz & Stegun 7.1.26 (|error| < 1.5e-7).
function erf(v: number): number {
  const s = v < 0 ? -1 : 1
  const a = Math.abs(v)
  const k = 1 / (1 + 0.3275911 * a)
  const poly = ((((1.061405429 * k - 1.453152027) * k + 1.421413741) * k - 0.284496736) * k + 0.254829592) * k
  return s * (1 - poly * Math.exp(-a * a))
}

/**
 * Fast frame renderer. Same density as the shader, computed by SCATTERING each
 * depth layer's gaussian into the rows it reaches instead of gathering every
 * layer at every pixel: surf() only depends on (x, z), so it is evaluated once
 * per column and layer, and a layer only touches the few rows within 4.5 of its
 * standard widths (the rest is below 1e-8). Each row receives the exact
 * average of the gaussian over its height (via erf), which anti-aliases the
 * thin folds when the image is rendered small and upscaled.
 */
export class SilkRenderer {
  private w = 0
  private h = 0
  private base = new Float32Array(0) // r, g, b, vignette per pixel
  private dens = new Float32Array(0)
  private sg = new Float64Array(2)

  private prepare(w: number, h: number): void {
    if (w === this.w && h === this.h) return
    this.w = w; this.h = h
    this.dens = new Float32Array(w * h)
    this.base = new Float32Array(w * h * 4)
    for (let r = 0; r < h; r++) {
      const y = (r + 0.5) / h
      for (let c = 0; c < w; c++) {
        const b = baseAt((c + 0.5) / w, y)
        this.base.set(b, (r * w + c) * 4)
      }
    }
  }

  /** Renders one RGBA frame of w x h pixels (row 0 = top) into `out`. */
  render(out: Uint8ClampedArray, w: number, h: number, t: number, p: SilkParams, n = GL_LAYERS): void {
    this.prepare(w, h)
    const dens = this.dens, base = this.base, sg = this.sg
    dens.fill(0)
    const S = 2 * p.sigma * p.sigma
    const K = 0.55 / (n * n)
    const R = 4.5
    const HALF_SQRT_PI = 0.886226925
    for (let c = 0; c < w; c++) {
      const x = (c + 0.5) / w
      for (let i = 0; i < n; i++) {
        surf(x, (i + 0.5) / n, t, p, sg)
        const yc = sg[0]
        const s2 = S + sg[1] * sg[1] * K
        const rs = Math.sqrt(s2)
        // Layer weight (sqrt(S/s2) / N) times the gaussian's integral factor,
        // divided by the row height to get the row average.
        const wgt = Math.sqrt(S / s2) / n * HALF_SQRT_PI * rs * h
        const r0 = Math.max(0, Math.floor((yc - R * rs) * h))
        const r1 = Math.min(h - 1, Math.floor((yc + R * rs) * h))
        if (r0 > r1) continue
        let ePrev = erf((r0 / h - yc) / rs)
        for (let r = r0; r <= r1; r++) {
          const eNext = erf(((r + 1) / h - yc) / rs)
          dens[r * w + c] += wgt * (eNext - ePrev)
          ePrev = eNext
        }
      }
    }
    const gain = p.gain
    const fr = FILLC[0], fg = FILLC[1], fb = FILLC[2]
    const dr = EDGEC[0] - fr, dg = EDGEC[1] - fg, db = EDGEC[2] - fb
    for (let k = 0, q = 0; k < w * h; k++, q += 4) {
      const a = dens[k] * gain
      const tc = Math.min(1, Math.max(0, (a - 0.25) / 1.6))
      const m = (1 - Math.exp(-a)) * 1.15
      const vig = base[q + 3] * 255
      // Small dither (like the shader's) so the upscaled dark gradients do not band.
      let hs = Math.imul(k ^ 0x9e3779b9, 0x85ebca6b)
      hs = Math.imul(hs ^ (hs >>> 13), 0xc2b2ae35)
      const d = (((hs ^ (hs >>> 16)) >>> 0) / 4294967296 - 0.5) * 1.5
      out[q] = (base[q] + (fr + dr * tc) * m) * vig + d
      out[q + 1] = (base[q + 1] + (fg + dg * tc) * m) * vig + d
      out[q + 2] = (base[q + 2] + (fb + db * tc) * m) * vig + d
      out[q + 3] = 255
    }
  }
}
