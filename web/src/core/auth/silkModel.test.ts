// Checks the CPU twin of the login shader (silkModel.ts) against values derived
// by hand from the GLSL `FRAG` in LoginAnimationGL.tsx.
import { describe, it, expect } from 'vitest'
import { surf, densityAt, shadePixel, SilkRenderer, type SilkParams } from './silkModel'
import { ANIM_DEFAULTS } from './animTuning'

const DEFAULTS: SilkParams = { ...ANIM_DEFAULTS }

describe('silkModel', () => {
  it('surf() matches the GLSL formula at x = z = t = 0', () => {
    // amp 1, uniform, no tilt/shift: y = 0.58 + 0.145 sin(0.5) + 0.090 sin(2.1) + 0.038 sin(3.7)
    const p: SilkParams = { shift: 0, sigma: 0.004, gain: 1, amp: 1, tilt: 0, nonUniform: 0 }
    const out = [0, 0]
    surf(0, 0, 0, p, out)
    expect(out[0]).toBeCloseTo(0.7070717, 6)
    // g = 0.145 cos(0.5) TAU 0.85 - 0.090 cos(2.1) TAU 1.15 + 0.038 cos(3.7) TAU 1.60
    expect(out[1]).toBeCloseTo(0.683919, 5)
  })

  it('a flat sheet gives exp(-1/2) one sigma away from it', () => {
    // amp 0, tilt 0: every layer at y = 0.58, slope 0 -> dens = exp(-dy^2 / (2 sigma^2)).
    const p: SilkParams = { shift: 0, sigma: 0.01, gain: 1, amp: 0, tilt: 0, nonUniform: 0 }
    expect(densityAt(0.3, 0.58, 5, p)).toBeCloseTo(1, 9)
    expect(densityAt(0.3, 0.59, 5, p)).toBeCloseTo(Math.exp(-0.5), 9)
  })

  it('background, halo and vignette far from the sheet', () => {
    const p = DEFAULTS
    expect(densityAt(0.5, 0.02, 80, p)).toBeLessThan(1e-6)
    const [r, g, b] = shadePixel(0.5, 0.02, 80, p)
    // mix(BG_TOP, BG_BOT, 0.02) + halo 0.09 * (1 - 0.394462 / 0.5), times vignette 0.888302
    expect(r).toBeCloseTo(0.0266830, 5)
    expect(g).toBeCloseTo(0.0619182, 5)
    expect(b).toBeCloseTo(0.1698203, 5)
  })

  it('stays in range and continuous in time', () => {
    const p = DEFAULTS
    for (let i = 0; i < 200; i++) {
      const x = (i * 0.37) % 1, y = (i * 0.61) % 1, t = 80 + i * 0.7
      const c0 = shadePixel(x, y, t, p)
      const c1 = shadePixel(x, y, t + 1e-4, p)
      for (let k = 0; k < 3; k++) {
        expect(Number.isFinite(c0[k])).toBe(true)
        expect(c0[k]).toBeGreaterThanOrEqual(0)
        expect(c0[k]).toBeLessThan(1.6)
        expect(Math.abs(c1[k] - c0[k])).toBeLessThan(0.02)
      }
    }
  })

  it('the fast renderer matches the per-pixel shader model', () => {
    // Fine grid so the row averaging of the fast path is close to point sampling.
    const w = 60, h = 600, t = 83.2
    const p: SilkParams = { ...DEFAULTS, sigma: 0.006 }
    const out = new Uint8ClampedArray(w * h * 4)
    new SilkRenderer().render(out, w, h, t, p)
    let sum = 0, count = 0, worst = 0
    for (let r = 0; r < h; r += 3) {
      for (let c = 0; c < w; c += 7) {
        const ref = shadePixel((c + 0.5) / w, (r + 0.5) / h, t, p)
        for (let k = 0; k < 3; k++) {
          const d = Math.abs(out[(r * w + c) * 4 + k] - Math.min(255, ref[k] * 255))
          sum += d; count++; worst = Math.max(worst, d)
        }
      }
    }
    expect(sum / count).toBeLessThan(1.5)
    expect(worst).toBeLessThan(40)
  })
})
