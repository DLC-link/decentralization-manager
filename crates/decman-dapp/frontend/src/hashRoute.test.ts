// @vitest-environment jsdom
// The route in the URL hash, read as the app reads it.
import { act, renderHook } from '@testing-library/react'
import { afterEach, expect, test } from 'vitest'

import { routeOf, useHashRoute } from './hashRoute'

afterEach(() => {
  window.location.hash = ''
})

test('a hash names its page, and an empty one opens the first page', () => {
  expect(routeOf('')).toBe('signing-info')
  expect(routeOf('#/')).toBe('signing-info')
  expect(routeOf('#/proposals')).toBe('proposals')
  expect(routeOf('#/party/treasury%3A%3A1220ab')).toBe('party/treasury::1220ab')
})

test('a hash that does not decode opens the first page', () => {
  expect(routeOf('#/%')).toBe('signing-info')
  expect(routeOf('#/party/%E0%A4%A')).toBe('signing-info')
})

test('the app starts on the first page from a hash that does not decode, and follows the next hash', async () => {
  window.location.hash = '#/%'
  const { result } = renderHook(() => useHashRoute())
  expect(result.current[0]).toBe('signing-info')

  await act(async () => {
    window.location.hash = '#/settings'
    window.dispatchEvent(new HashChangeEvent('hashchange'))
  })
  expect(result.current[0]).toBe('settings')
})
