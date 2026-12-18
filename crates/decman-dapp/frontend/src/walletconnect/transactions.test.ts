import { describe, expect, test } from 'vitest'

import { commandsLine, readTransactionRequest } from './transactions'

const PARTY = `shared::1220${'5e'.repeat(32)}`
const OTHER = `someone::1220${'0f'.repeat(32)}`
const DAPP = { name: 'Example dApp', url: 'https://dapp.example' }
const CREATE = { CreateCommand: { templateId: '#pkg:Main:Iou', createArguments: { owner: PARTY } } }

describe('transaction requests', () => {
  test('act as the party and keep the rest of the prepare request', () => {
    const request = readTransactionRequest(
      { commandId: 'cmd-1', commands: [CREATE], actAs: [PARTY], synchronizerId: 'sync::1220ab' },
      PARTY,
      DAPP,
    )
    expect(request).toEqual({
      party: PARTY,
      commandId: 'cmd-1',
      commands: [CREATE],
      disclosedContracts: [],
      synchronizerId: 'sync::1220ab',
      packageIdSelectionPreference: [],
      dapp: DAPP,
    })
  })

  test('give a request without a command id a new one', () => {
    const request = readTransactionRequest({ commands: [CREATE] }, PARTY, DAPP)
    expect(request.commandId).toMatch(/^decman-dapp-wc-/)
  })

  test('refuse another party in actAs or readAs, and malformed commands', () => {
    expect(() => readTransactionRequest({ commands: [CREATE], actAs: [OTHER] }, PARTY, DAPP)).toThrow(OTHER)
    expect(() => readTransactionRequest({ commands: [CREATE], readAs: [OTHER] }, PARTY, DAPP)).toThrow(OTHER)
    expect(() => readTransactionRequest({ commands: [] }, PARTY, DAPP)).toThrow('at least one command')
    expect(() => readTransactionRequest({ commands: [{ SubmitCommand: {} }] }, PARTY, DAPP)).toThrow('exactly one of')
    expect(() => readTransactionRequest({ commands: [CREATE], commandId: '' }, PARTY, DAPP)).toThrow('commandId')
  })

  test('name the first command in one line', () => {
    const exercise = {
      ExerciseCommand: {
        templateId: 'abc123:Splice.Amulet:Amulet',
        contractId: '00',
        choice: 'Transfer',
        choiceArgument: {},
      },
    }
    expect(commandsLine([exercise])).toBe('Exercise Transfer on Splice.Amulet:Amulet')
    expect(commandsLine([CREATE, exercise])).toBe('Create Main:Iou and 1 more')
  })
})
