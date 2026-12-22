// Calls to a Token Standard registry, the HTTP API that an instrument's admin
// serves. A transfer or an accept reads values and contracts that the party
// cannot see on the ledger. The registry returns them as a choice context.

/** A registry's base URL, which ends before `/registry/`, and an optional bearer token. */
export type RegistryConnection = { url: string; token: string }

/** A contract that the transaction reads but the party cannot see, in the registry's shape. */
export type RegistryContract = {
  templateId: string
  contractId: string
  createdEventBlob: string
  synchronizerId: string
}

export type ChoiceContext = { choiceContextData: unknown; disclosedContracts: RegistryContract[] }

export type TransferFactory = { factoryId: string; transferKind: string; choiceContext: ChoiceContext }

// A registry that never answers would otherwise hold a call forever.
const CALL_TIMEOUT_MS = 30_000

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null

async function call(registry: RegistryConnection, path: string, body?: object): Promise<Record<string, unknown>> {
  const url = `${registry.url.replace(/\/+$/, '')}${path}`
  let response: Response
  try {
    response = await fetch(url, {
      method: body === undefined ? 'GET' : 'POST',
      headers: {
        ...(registry.token ? { Authorization: `Bearer ${registry.token}` } : {}),
        ...(body === undefined ? {} : { 'Content-Type': 'application/json' }),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(CALL_TIMEOUT_MS),
    })
  } catch (error) {
    throw new Error(`Cannot reach the registry at ${url}: ${error instanceof Error ? error.message : String(error)}`)
  }
  const text = await response.text()
  if (!response.ok) {
    throw new Error(`The registry at ${url} answered ${response.status}: ${text || 'no details'}`)
  }
  let answer: unknown
  try {
    answer = JSON.parse(text)
  } catch {
    answer = null
  }
  if (!isRecord(answer)) throw new Error(`The registry at ${url} did not answer with a JSON object.`)
  return answer
}

/** The instrument admin that the registry serves. */
export async function registryAdmin(registry: RegistryConnection): Promise<string> {
  const { adminId } = await call(registry, '/registry/metadata/v1/info')
  if (typeof adminId !== 'string' || !adminId.includes('::')) {
    throw new Error('The registry did not report the party id of its instrument admin.')
  }
  return adminId
}

function contractOf(value: unknown): RegistryContract {
  const c = isRecord(value) ? value : {}
  if (typeof c.contractId !== 'string' || typeof c.createdEventBlob !== 'string') {
    throw new Error('The registry sent a contract without its id or its blob.')
  }
  return {
    templateId: typeof c.templateId === 'string' ? c.templateId : '',
    contractId: c.contractId,
    createdEventBlob: c.createdEventBlob,
    synchronizerId: typeof c.synchronizerId === 'string' ? c.synchronizerId : '',
  }
}

function choiceContextOf(value: unknown): ChoiceContext {
  const c = isRecord(value) ? value : {}
  if (!Array.isArray(c.disclosedContracts)) throw new Error('The registry sent no choice context.')
  return { choiceContextData: c.choiceContextData ?? null, disclosedContracts: c.disclosedContracts.map(contractOf) }
}

/**
 * The factory that runs a transfer with `choiceArguments`, which the
 * registry reads to pick the factory and its context.
 */
export async function transferFactory(registry: RegistryConnection, choiceArguments: object): Promise<TransferFactory> {
  const answer = await call(registry, '/registry/transfer-instruction/v1/transfer-factory', {
    choiceArguments,
    excludeDebugFields: true,
  })
  const { factoryId, transferKind } = answer
  if (typeof factoryId !== 'string' || typeof transferKind !== 'string') {
    throw new Error('The registry did not name a transfer factory.')
  }
  return { factoryId, transferKind, choiceContext: choiceContextOf(answer.choiceContext) }
}

/** Whether `contractId` is a Canton contract id: hex that starts with 00. */
export function isContractId(contractId: string): boolean {
  return /^00(?:[0-9a-f]{2}){32,}$/u.test(contractId)
}

/** The context to accept the transfer instruction `instructionId`. */
export async function acceptContext(registry: RegistryConnection, instructionId: string): Promise<ChoiceContext> {
  // The id goes into the URL's path, so anything but hex could change the path.
  if (!isContractId(instructionId)) throw new Error('The transfer offer has no valid contract id.')
  const path = `/registry/transfer-instruction/v1/${instructionId}/choice-contexts/accept`
  return choiceContextOf(await call(registry, path, { excludeDebugFields: true }))
}
