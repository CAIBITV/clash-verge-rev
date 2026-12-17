import {
  delayProxyByName,
  healthcheckNodeInProvider,
} from 'tauri-plugin-mihomo-api'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'

import type { InteractableProxyMember } from '@/types/proxy-view'

import { refreshTrayMenu } from './cmds'
import delayManager from './delay'

vi.mock('tauri-plugin-mihomo-api', () => ({
  delayProxyByName: vi.fn(async () => ({ delay: 120 })),
  healthcheckNodeInProvider: vi.fn(async () => ({ delay: 120 })),
}))

vi.mock('./cmds', () => ({
  refreshTrayMenu: vi.fn(async () => undefined),
}))

const coreNode = (name: string) =>
  ({
    kind: 'node',
    ref: { kind: 'node', name, recordId: `c:${name}` },
    node: {
      recordId: `c:${name}`,
      name,
      history: [],
      source: { kind: 'core', proxyName: name },
    },
  }) as unknown as InteractableProxyMember

const providerNode = (name: string, providerName: string) =>
  ({
    kind: 'node',
    ref: { kind: 'node', name, recordId: `p:${providerName}:${name}` },
    node: {
      recordId: `p:${providerName}:${name}`,
      name,
      history: [],
      source: { kind: 'provider', providerName, proxyName: name },
    },
  }) as unknown as InteractableProxyMember

const flush = () => new Promise((resolve) => setTimeout(resolve, 0))

let settles = 0
let unsubscribe: () => void

beforeEach(() => {
  settles = 0
  vi.mocked(delayProxyByName).mockReset()
  vi.mocked(delayProxyByName).mockResolvedValue({ delay: 120 })
  vi.mocked(healthcheckNodeInProvider).mockReset()
  vi.mocked(healthcheckNodeInProvider).mockResolvedValue({ delay: 120 })
  vi.mocked(refreshTrayMenu).mockClear()
  unsubscribe = delayManager.addGroupListener('g', () => {
    settles += 1
  })
})

afterEach(() => unsubscribe())

describe('group delay completion', () => {
  test('notifies once and refreshes tray after a batch settles', async () => {
    const proxies = Array.from({ length: 6 }, (_, index) =>
      coreNode(`n${index}`),
    )

    await delayManager.checkListDelay(proxies, 'g', 5000, 2)
    await flush()

    expect(settles).toBe(1)
    expect(refreshTrayMenu).toHaveBeenCalledTimes(1)
  })

  test('notifies only listeners for the completed group and refreshes tray once', async () => {
    let other = 0
    const stop = delayManager.addGroupListener('other', () => {
      other += 1
    })

    await delayManager.checkDelay(coreNode('a'), 'g', 5000)
    await flush()

    expect(settles).toBe(1)
    expect(other).toBe(0)
    expect(refreshTrayMenu).toHaveBeenCalledTimes(1)
    stop()
  })

  test('waits for timeout auto-retry to settle before refreshing tray', async () => {
    let resolveRetry!: (value: { delay: number }) => void
    vi.mocked(healthcheckNodeInProvider)
      .mockResolvedValueOnce({ delay: 0 })
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveRetry = resolve
          }),
      )

    const pending = delayManager.checkDelay(
      providerNode('shared', 'provider-a'),
      'g',
      5000,
    )
    await flush()

    expect(healthcheckNodeInProvider).toHaveBeenCalledTimes(2)
    expect(settles).toBe(0)
    expect(refreshTrayMenu).not.toHaveBeenCalled()

    resolveRetry({ delay: 88 })
    const result = await pending
    await flush()

    expect(result.delay).toBe(88)
    expect(settles).toBe(1)
    expect(refreshTrayMenu).toHaveBeenCalledTimes(1)
  })

  test('refreshes tray once after a batch with retried timeouts finishes', async () => {
    vi.mocked(delayProxyByName)
      .mockResolvedValueOnce({ delay: 0 })
      .mockResolvedValueOnce({ delay: 64 })
      .mockResolvedValue({ delay: 90 })

    const proxies = [
      coreNode('flaky'),
      coreNode('steady-1'),
      coreNode('steady-2'),
    ]
    await delayManager.checkListDelay(proxies, 'g', 5000, 2)
    await flush()

    expect(delayProxyByName).toHaveBeenCalledTimes(4)
    expect(settles).toBe(1)
    expect(refreshTrayMenu).toHaveBeenCalledTimes(1)
  })
})
