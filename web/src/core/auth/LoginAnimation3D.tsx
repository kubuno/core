import { useEffect, useRef } from 'react'
import { animTuning } from './animTuning'
import { SilkRenderer, GL_LAYERS, type SilkParams } from './silkModel'
import type { SilkFrameRequest, SilkFrameResult } from './silkWorker'

// CPU rendering of the login "silk", used when WebGL is unavailable (disabled
// by the user or policy, blocklisted driver, lost context). It draws the SAME
// picture as LoginAnimationGL: the shader model is reproduced in ./silkModel.ts
// (same maths, constants, parameters and time base) and computed in a Web
// Worker at a low internal resolution, then upscaled with image smoothing (the
// picture is smooth by nature, so the upscale is invisible).
//
// The internal grid is anisotropic: the sheet varies slowly along x but its
// luminous folds are thin along y, so rows are ANISO times denser than columns.
// Its pixel count adapts (downwards only) to the measured render time.
// Without Worker support the frames are computed on the main thread, smaller
// and at a capped frame rate.

const ANISO = 3
const WORKER_BUDGET = 60_000   // initial internal pixel count (worker)
const LOCAL_BUDGET = 16_000    // initial internal pixel count (main thread)
const MIN_BUDGET = 8_000
const WORKER_TARGET_MS = 16    // render time aimed at in the worker
const LOCAL_TARGET_MS = 6      // main-thread render time budget per frame
const LOCAL_INTERVAL_MS = 50   // main-thread frame interval (about 20 fps)

function silkParams(): SilkParams {
  const p = animTuning.get()
  return { shift: p.shift, sigma: p.sigma, gain: p.gain, amp: p.amp, tilt: p.tilt, nonUniform: p.nonUniform }
}

// `yShift` is accepted for API parity with LoginAnimationGL (which ignores it
// too: the vertical position comes from animTuning.shift).
export default function LoginAnimation3D({ yShift = 0 }: { yShift?: number }) {
  const canvasRef = useRef<HTMLCanvasElement>(null)

  useEffect(() => {
    const cv = canvasRef.current
    if (!cv) return
    const ctx = cv.getContext('2d', { alpha: false })
    const small = document.createElement('canvas')
    const sctx = small.getContext('2d')
    if (!ctx || !sctx) return

    let worker: Worker | null = null
    try {
      worker = new Worker(new URL('./silkWorker.ts', import.meta.url), { type: 'module' })
    } catch {
      worker = null
    }
    let local: SilkRenderer | null = worker ? null : new SilkRenderer()
    let budget = worker ? WORKER_BUDGET : LOCAL_BUDGET

    let t = 80, last = 0, raf = 0, lastLocal = 0
    let busy = false, pending = false, disposed = false
    let cssW = 0, cssH = 0, gridW = 0, gridH = 0
    let spare: ArrayBuffer | undefined
    const samples: number[] = []
    const reduced = matchMedia('(prefers-reduced-motion: reduce)').matches

    function sizeGrid() {
      const s = Math.sqrt((cssW * cssH) / (ANISO * budget))
      gridW = Math.max(8, Math.round(cssW / (ANISO * s)))
      gridH = Math.max(8, Math.round(cssH / s))
    }

    function draw(w: number, h: number, buf: ArrayBuffer) {
      if (small.width !== w || small.height !== h) { small.width = w; small.height = h }
      sctx!.putImageData(new ImageData(new Uint8ClampedArray(buf), w, h), 0, 0)
      ctx!.imageSmoothingEnabled = true
      ctx!.imageSmoothingQuality = 'high'
      ctx!.drawImage(small, 0, 0, cv!.width, cv!.height)
    }

    // Lowers the internal resolution when frames take too long (never raises
    // it again, so it cannot oscillate).
    function adapt(ms: number) {
      cv!.dataset.frameMs = ms.toFixed(1)
      cv!.dataset.grid = `${gridW}x${gridH}`
      samples.push(ms)
      if (samples.length < 5) return
      samples.sort((a, b) => a - b)
      const typical = samples[samples.length >> 1]
      samples.length = 0
      const target = local ? LOCAL_TARGET_MS : WORKER_TARGET_MS
      if (typical <= target || budget <= MIN_BUDGET) return
      budget = Math.max(MIN_BUDGET, budget * Math.max(0.5, target / typical))
      sizeGrid()
    }

    function renderLocal() {
      const w = gridW, h = gridH
      const buf = spare && spare.byteLength === w * h * 4 ? spare : new ArrayBuffer(w * h * 4)
      const t0 = performance.now()
      local!.render(new Uint8ClampedArray(buf), w, h, t, silkParams(), GL_LAYERS)
      const ms = performance.now() - t0
      spare = buf
      draw(w, h, buf)
      adapt(ms)
    }

    function requestFrame() {
      if (disposed || !gridW) return
      if (local) { renderLocal(); return }
      if (busy) { pending = true; return }
      busy = true
      const msg: SilkFrameRequest = { w: gridW, h: gridH, t, params: silkParams(), layers: GL_LAYERS, buf: spare }
      worker!.postMessage(msg, spare ? [spare] : [])
      spare = undefined
    }

    function switchToLocal() {
      worker?.terminate()
      worker = null
      busy = false
      local = new SilkRenderer()
      budget = Math.min(budget, LOCAL_BUDGET)
      sizeGrid()
      requestFrame()
    }

    if (worker) {
      worker.onmessage = (e: MessageEvent<SilkFrameResult>) => {
        busy = false
        if (disposed) return
        const { w, h, buf, ms } = e.data
        draw(w, h, buf)
        spare = buf
        adapt(ms)
        if (pending) { pending = false; requestFrame() }
      }
      // A worker that cannot start (no module worker support, blocked script)
      // reports here: compute on the main thread instead.
      worker.onerror = (e) => { e.preventDefault(); if (!disposed) switchToLocal() }
    }

    function resize() {
      const rect = cv!.getBoundingClientRect()
      if (rect.width < 2 || rect.height < 2) return
      // The upscaled picture is smooth: device pixels beyond 1x add nothing.
      const DPR = Math.min(1, window.devicePixelRatio || 1)
      const w = Math.max(2, Math.round(rect.width * DPR))
      const h = Math.max(2, Math.round(rect.height * DPR))
      cssW = rect.width; cssH = rect.height
      sizeGrid()
      if (w !== cv!.width || h !== cv!.height) { cv!.width = w; cv!.height = h }
      requestFrame()
    }

    function frame(now: number) {
      const ms = now - last; last = now
      // Same time base as LoginAnimationGL: real elapsed time (bounded) x speed.
      const dt = Math.min(0.1, ms / 1000 || 0)
      t += dt * animTuning.get().speed
      if (!local) {
        if (!busy) requestFrame()
      } else if (now - lastLocal >= LOCAL_INTERVAL_MS) {
        lastLocal = now
        requestFrame()
      }
      raf = requestAnimationFrame(frame)
    }

    const onVisibility = () => { if (!document.hidden) last = performance.now() }
    document.addEventListener('visibilitychange', onVisibility)

    const ro = new ResizeObserver(() => resize())
    ro.observe(cv)
    resize()

    // Reduced motion: still reflect slider changes on the static frame.
    const unsubTune = animTuning.subscribe(() => { if (reduced) requestFrame() })

    if (!reduced) {
      last = performance.now()
      raf = requestAnimationFrame(frame)
    }

    return () => {
      disposed = true
      cancelAnimationFrame(raf)
      unsubTune()
      ro.disconnect()
      document.removeEventListener('visibilitychange', onVisibility)
      worker?.terminate()
    }
  }, [yShift])

  return (
    <canvas
      ref={canvasRef}
      aria-hidden="true"
      className="absolute inset-0 w-full h-full"
      style={{ display: 'block' }}
    />
  )
}
