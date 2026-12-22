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
