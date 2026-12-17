import {
  delayProxyByName,
  healthcheckNodeInProvider,
} from 'tauri-plugin-mihomo-api'
import { beforeEach, describe, expect, test, vi } from 'vitest'

import type { InteractableProxyMember } from '@/types/proxy-view'

import { refreshTrayMenu } from './cmds'
import delayManager from './delay'

vi.mock('tauri-plugin-mihomo-api', () => ({
  delayProxyByName: vi.fn(),
  healthcheckNodeInProvider: vi.fn(),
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

beforeEach(() => {
  vi.mocked(delayProxyByName).mockReset()
  vi.mocked(healthcheckNodeInProvider).mockReset()
  vi.mocked(refreshTrayMenu).mockClear()
})

describe('tray refresh after delay tests', () => {
  test('waits for a timed-out single test to finish its retry', async () => {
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
    expect(refreshTrayMenu).not.toHaveBeenCalled()

    resolveRetry({ delay: 88 })
    expect((await pending).delay).toBe(88)
    await flush()

    expect(refreshTrayMenu).toHaveBeenCalledTimes(1)
  })

  test('refreshes once after a batch including retried timeouts', async () => {
    vi.mocked(delayProxyByName)
      .mockResolvedValueOnce({ delay: 0 })
      .mockResolvedValueOnce({ delay: 64 })
      .mockResolvedValue({ delay: 90 })

    await delayManager.checkListDelay(
      [coreNode('flaky'), coreNode('steady-1'), coreNode('steady-2')],
      'g',
      5000,
      2,
    )
    await flush()

    expect(delayProxyByName).toHaveBeenCalledTimes(4)
    expect(refreshTrayMenu).toHaveBeenCalledTimes(1)
  })
})
