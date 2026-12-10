import { useTranslation } from 'react-i18next'
import { FlaskConical } from 'lucide-react'
import { useDemoMode } from '../../api/demoMode'

/**
 * Discreet strip shown on a demo instance (`server.demo_mode`): the data is
 * fictional and accounts are deleted after 24 hours. Renders nothing otherwise.
 */
export default function DemoBanner() {
  const { t } = useTranslation()
  const demo = useDemoMode()
  if (!demo) return null
  return (
    <div
      role="note"
      className="flex items-center justify-center gap-2 px-3 py-1 text-xs text-text-secondary bg-primary/10 border-b border-primary/20"
    >
      <FlaskConical size={13} className="text-primary flex-shrink-0" />
      <span>
        <strong className="font-semibold text-text-primary">
          {t('shell.demo_badge', { defaultValue: 'Demo' })}
        </strong>
        {' - '}
        {t('shell.demo_body', {
          defaultValue: 'fictional data, accounts deleted after 24 hours. External connections are disabled.',
        })}
      </span>
    </div>
  )
}
