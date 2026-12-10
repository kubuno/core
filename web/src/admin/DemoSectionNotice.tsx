import { useTranslation } from 'react-i18next'
import { FlaskConical } from 'lucide-react'

/**
 * Explains why an administration section is unavailable in the demo: it would
 * configure a connection to a third party, which the server refuses with
 * HTTP 403 `DEMO_DISABLED`.
 */
export default function DemoSectionNotice() {
  const { t } = useTranslation()
  return (
    <div className="m-6 flex items-start gap-3 rounded-lg border border-primary/30 bg-primary/5 p-4 text-sm text-text-secondary">
      <FlaskConical size={18} className="mt-0.5 flex-shrink-0 text-primary" />
      <div>
        <p className="font-medium text-text-primary">
          {t('admin.demo_disabled_title', { defaultValue: 'Disabled in the demo' })}
        </p>
        <p className="mt-1 leading-relaxed">
          {t('admin.demo_disabled_body', {
            defaultValue: 'This section connects the instance to external services (identity providers, mail relay, remote databases, module catalogue...). It is turned off in the public demo.',
          })}
        </p>
      </div>
    </div>
  )
}
