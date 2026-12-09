import i18n from 'i18next'
import { beforeAll, describe, expect, it } from 'vitest'
import { ensureServerMessages, localizeServerMessage } from './serverMessages'

describe('server messages in French', () => {
  beforeAll(async () => {
    await i18n.init({ lng: 'fr', resources: {} })
    await ensureServerMessages('fr')
  })

  it('translates a known sentence', () => {
    expect(localizeServerMessage('Invalid credentials')).toBe('Identifiants invalides')
  })

  it('fills the placeholders of a template', () => {
    expect(localizeServerMessage('Unknown or disabled SSO provider: okta'))
      .toBe('Fournisseur SSO inconnu ou désactivé: okta')
  })

  it('keeps an unknown sentence as the server sent it', () => {
    expect(localizeServerMessage('Something nobody translated')).toBe('Something nobody translated')
  })

  it('leaves English alone', async () => {
    await i18n.changeLanguage('en')
    expect(localizeServerMessage('Invalid credentials')).toBe('Invalid credentials')
    await i18n.changeLanguage('fr')
  })
})
