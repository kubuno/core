/**
 * The parts of `AdminPage.kbview` still written in React (the codemod could not convert them; see the
 * TODO comments in the view). Each is rendered by a `<ReactHost>` with the values it reads as props.
 */
import AdminSectionBoundary from "../AdminSectionBoundary"
import DemoSectionNotice from "../DemoSectionNotice"
import { useDemoMode } from "../../core/api/demoMode"
import type { AdminPage } from './AdminPage'

/**
 * Sections that only exist to configure an external connection. In a demo
 * instance (`server.demo_mode`) they are replaced by an explanation; the
 * server refuses the matching writes in any case.
 */
const DEMO_HIDDEN_TABS = new Set([
  'marketplace', 'sso', 'ldap', 'data-migration', 'email', 'network', 'database',
])

export function Part1({ tab, Section, forSection, navigate }: { tab: NonNullable<AdminPage['tab']>; Section: NonNullable<AdminPage['Section']>; forSection: NonNullable<AdminPage['forSection']>; navigate: NonNullable<AdminPage['navigate']> }) {
  const demo = useDemoMode()
  if (demo && DEMO_HIDDEN_TABS.has(String(tab))) return <DemoSectionNotice />
  return (
    <AdminSectionBoundary key={tab}>
            {Section && <Section params={forSection} navigate={navigate} />}
          </AdminSectionBoundary>
  )
}
