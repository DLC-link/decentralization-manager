// @vitest-environment jsdom
// A dApp's name with its icon, rendered.
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, expect, test } from 'vitest'

import { DappName } from './components'

afterEach(cleanup)

const dapp = { name: 'Example dApp', url: 'https://dapp.example', icons: ['https://dapp.example/icon.png'] }

test("shows the dApp's icon while it loads", () => {
  const { container } = render(<DappName dapp={dapp} />)

  expect(container.querySelector('img')?.getAttribute('src')).toBe('https://dapp.example/icon.png')
  expect(screen.queryByText('E')).toBeNull()
})

test('shows the first letter of the name when the icon fails to load', () => {
  const { container } = render(<DappName dapp={dapp} />)

  fireEvent.error(container.querySelector('img')!)

  expect(container.querySelector('img')).toBeNull()
  expect(screen.getByText('E')).toBeTruthy()
})

test('shows the first letter of the name when the dApp has no HTTPS icon', () => {
  const { container } = render(<DappName dapp={{ ...dapp, icons: ['http://dapp.example/icon.png'] }} />)

  expect(container.querySelector('img')).toBeNull()
  expect(screen.getByText('E')).toBeTruthy()
})
