import { describe, expect, test } from 'vitest'

import { commandsLine, readTransactionRequest } from './transactions'

const PARTY = `shared::1220${'5e'.repeat(32)}`
const OTHER = `someone::1220${'0f'.repeat(32)}`
const DAPP = { name: 'Example dApp', url: 'https://dapp.example' }
const CREATE = { CreateCommand: { templateId: '#pkg:Main:Iou', createArguments: { owner: PARTY } } }
const DEFAULT_ID = 'decman-dapp-wc-0a1b2c3d-17'
const read = (params: unknown) => readTransactionRequest(params, PARTY, DAPP, DEFAULT_ID)

describe('transaction requests', () => {
  test('act as the party and keep the rest of the prepare request', () => {
    const request = read({ commandId: 'cmd-1', commands: [CREATE], actAs: [PARTY], synchronizerId: 'sync::1220ab' })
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

  test('give a request without a command id the id that the caller derives from the request', () => {
    expect(read({ commands: [CREATE] }).commandId).toBe(DEFAULT_ID)
  })

  test('refuse another party in actAs or readAs, and malformed commands', () => {
    expect(() => read({ commands: [CREATE], actAs: [OTHER] })).toThrow(OTHER)
    expect(() => read({ commands: [CREATE], readAs: [OTHER] })).toThrow(OTHER)
    expect(() => read({ commands: [] })).toThrow('at least one command')
    expect(() => read({ commands: [{ SubmitCommand: {} }] })).toThrow('exactly one of')
    expect(() => read({ commands: [CREATE], commandId: '' })).toThrow('commandId')
  })

  test('repeat at most 100 characters of the other parties that a request names', () => {
    const many = Array.from({ length: 2_000 }, (_, i) => `${OTHER}${i}`)
    let error: unknown
    try {
      read({ commands: [CREATE], actAs: many })
    } catch (caught) {
      error = caught
    }
    expect(error).toMatchObject({ code: 4100 })
    expect((error as Error).message.length).toBeLessThan(200)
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
