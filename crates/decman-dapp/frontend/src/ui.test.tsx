// @vitest-environment jsdom
// The status squares and the squares of signatures and approvals, rendered.
import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, expect, test } from 'vitest'

import { Confirmations, Status } from './ui'

afterEach(cleanup)

/** The kind of each status square on the page, in order. */
const marks = () => Array.from(document.querySelectorAll('[data-status-mark]')).map((m) => m.getAttribute('data-status-mark'))

test('a status shows its square and its label, so colour is never the only sign', () => {
  render(<Status kind="failed">Does not verify</Status>)

  expect(marks()).toEqual(['failed'])
  expect(screen.getByText('Does not verify')).toBeTruthy()
})

test('each member is a square, solid once they are in, and the count is against the threshold', () => {
  const members = [
    { key: 'a', name: 'alice', done: false },
    { key: 'b', name: 'bob', done: true },
    { key: 'c', name: 'carol', done: false },
  ]
  render(<Confirmations members={members} threshold={2} verb="signed" />)

  // The members who are in come first, and each square names its member.
  expect(screen.getAllByRole('img').map((square) => square.getAttribute('aria-label'))).toEqual([
    'bob signed',
    'alice has not signed',
    'carol has not signed',
  ])
  expect(marks()).toEqual(['solid', 'pending', 'pending'])
  expect(screen.getByText('1 of 2 signed')).toBeTruthy()
})

test('a check follows once enough members are in', () => {
  const members = ['a', 'b', 'c'].map((key) => ({ key, name: key, done: key !== 'c' }))
  render(<Confirmations label="Covalidator approvals" members={members} threshold={2} verb="approved" />)

  expect(marks()).toEqual(['solid', 'solid', 'pending', 'ok'])
  expect(screen.getByText('Enough approved (2 of 2)')).toBeTruthy()
  expect(screen.getByText('Covalidator approvals')).toBeTruthy()
})
