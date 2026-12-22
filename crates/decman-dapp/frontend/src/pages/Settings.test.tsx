// @vitest-environment jsdom
// The settings page, rendered in jsdom with the dApp's own modules.
import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'

import { memoryStorage } from '../test/fakeWalletExtension'
import { Settings } from './Settings'

beforeEach(() => {
  vi.stubGlobal('localStorage', memoryStorage())
})

afterEach(() => {
  cleanup()
  vi.unstubAllGlobals()
  vi.unstubAllEnvs()
})

const field = (label: RegExp) => screen.getByLabelText(label) as HTMLInputElement

/** The four fields that the localnet may prefill, with what they hold. */
function prefilled() {
  return {
    registryUrl: field(/^Registry URL/).value,
    registryToken: field(/^Token, for test networks only/).value,
    covalidatorUrl: field(/^Participant JSON Ledger API URL/).value,
    covalidatorToken: field(/^Token(?!, for test networks)/).value,
    participants: document.querySelectorAll('datalist option').length,
  }
}

test('a production build starts every field empty and offers no localnet participants', () => {
  vi.stubEnv('DEV', false)
  render(<Settings />)

  expect(prefilled()).toEqual({
    registryUrl: '',
    registryToken: '',
    covalidatorUrl: '',
    covalidatorToken: '',
    participants: 0,
  })
  expect(screen.queryByText(/localnet/)).toBeNull()
})

test('a dev build prefills the localnet', () => {
  vi.stubEnv('DEV', true)
  render(<Settings />)

  const values = prefilled()
  expect(values.registryUrl).toBe('/registries/localnet')
  expect(values.covalidatorUrl).toBe('/participants/sv')
  expect(values.registryToken).not.toBe('')
  expect(values.covalidatorToken).toBe(values.registryToken)
  expect(values.participants).toBe(3)
})

test('the registry token field says that it is for test networks only', () => {
  render(<Settings />)

  const field = screen.getByLabelText(/^Token, for test networks only/) as HTMLInputElement
  expect(field.type).toBe('password')
  expect(
    screen.getByText(
      /The browser stores the token as plain text\. Never paste a validator's credential on a real network\./,
    ),
  ).toBeTruthy()
})
