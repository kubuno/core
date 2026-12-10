import { useEffect, useState } from 'react'
import { getPublicConfig } from './publicConfig'

/**
 * Whether this instance runs in demo mode (`server.demo_mode`, served as
 * `demo.mode` by `/api/v1/config`). In a demo the core refuses every external
 * connection (HTTP 403 `DEMO_DISABLED`); the UI hides the matching controls.
 * `false` until the public config has loaded, and when it cannot be read.
 */
export function useDemoMode(): boolean {
  const [demo, setDemo] = useState(false)
  useEffect(() => {
    let cancelled = false
    getPublicConfig()
      .then((c) => { if (!cancelled) setDemo(c['demo.mode'] === true) })
      .catch(() => {})
    return () => { cancelled = true }
  }, [])
  return demo
}
