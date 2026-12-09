/**
 * Server messages in the user's language.
 *
 * The server states its messages in English (the baseline of the API) next to a stable
 * `code`. Most of them carry no code of their own, and the console shows them as they are,
 * so a French user would read English sentences. `serverMessages.fr.json` maps every
 * English sentence the server emits to its French text (exact sentences, plus templates for
 * the ones carrying `{placeholders}`); it is loaded only for French, on demand.
 *
 * Unknown sentences, and every other language, show the server's English unchanged.
 */
import i18n from 'i18next'

interface Catalog {
  exact: Record<string, string>
  templates: Record<string, string>
}

interface Template {
  pattern: RegExp
  names: string[]
  french: string
}

let catalog: Catalog | null = null
let templates: Template[] = []
let loading: Promise<void> | null = null

const escapeRegex = (text: string) => text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')

function compile(english: string, french: string): Template {
  const names: string[] = []
  let source = ''
  let last = 0
  for (const match of english.matchAll(/\{([A-Za-z_0-9]*)\}/g)) {
    source += escapeRegex(english.slice(last, match.index))
    source += '([\\s\\S]*?)'
    names.push(match[1])
    last = match.index + match[0].length
  }
  source += escapeRegex(english.slice(last))
  return { pattern: new RegExp(`^${source}$`), names, french }
}

/** Loads the French table (once). Called when the French locale is loaded. */
export function ensureServerMessages(lng: string): Promise<void> {
  if (lng !== 'fr') return Promise.resolve()
  if (!loading) {
    loading = import('./serverMessages.fr.json')
      .then((module) => {
        catalog = module.default as Catalog
        templates = Object.entries(catalog.templates).map(([en, fr]) => compile(en, fr))
      })
      .catch(() => {
        // Table unreachable (network, deployment): keep the server's English.
        loading = null
      })
  }
  return loading
}

/** `message` in the current language when the server's sentence is known, else unchanged. */
export function localizeServerMessage(message: string): string {
  if (!catalog || !(i18n.language ?? '').startsWith('fr') || typeof message !== 'string') return message
  const exact = catalog.exact[message]
  if (exact) return exact
  for (const template of templates) {
    const match = template.pattern.exec(message)
    if (!match) continue
    let positional = 0
    return template.french.replace(/\{([A-Za-z_0-9]*)\}/g, (placeholder, name: string) => {
      const index = name === '' ? positional++ : template.names.indexOf(name)
      return index >= 0 && match[index + 1] !== undefined ? match[index + 1] : placeholder
    })
  }
  return message
}
