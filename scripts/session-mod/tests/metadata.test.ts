import { expect, mock, test } from 'claude-code/testing'
import { tracker, reset, begin, finish, isMainRequest, sent, answered, display, parseServing } from '../hooks/identity'
import type { HttpInit, HttpResponse } from 'claude-code'
const model = 'claude-opus-5-5'
const step = { turnId: 'turn-1', index: 0, model, messageCount: 59 }
const url = 'https://api.anthropic.com/v1/messages'
const request = (overrides = {}): HttpInit => ({ method: 'POST', body: JSON.stringify({ model, messages: [{ role: 'user', content: 'native request' }], tools: [{ name: 'Bash' }], ...overrides }) })
const response = (served?: string, status = 200): HttpResponse => ({ status, ok: status === 200, headers: served ? { 'x-claude-codex-served-by': served } : {}, text: '', isStreaming: true, sendIndex: 2 })

test('native band is absent before the first confirmation and in headless sessions', async ($, on) => {
  mock.env(on, {})
  on('session.model', () => ({ value: model }))
  on('session.start', (_$, e) => ({ cwd: e.cwd }))
  on('command.register', (_$, e) => ({ value: { command: e.name } }))
  const band = { plugin: 'cc-proxy-session', component: 'AbovePrompt', surface: 'terminal', requestId: 'metadata', props: { hasSurvey: false, isCollapsed: false, isWorking: false, maxRows: 4, bodyColumns: 80, scroll: { offset: 0, bodyRows: 4 }, view: {} } } as const
  await $.session.start({ cwd: '/work', surface: 'terminal', isInteractive: true })
  const ui = await $.ui.mount(band)
  expect(await ui.find({ type: 'Text' })).toBe(undefined)
  await ui.unmount()
  await $.session.start({ cwd: '/work', surface: null, isInteractive: false })
  const headless = await $.ui.mount(band)
  expect(await headless.find({ type: 'Text' })).toBe(undefined)
  await headless.unmount()
})

test('no display before actual header; response/stream not consumed or modified', () => {
  const state = tracker(), init = request(), reply = response('codex/gpt-6.1-sol')
  expect(display(state)).toBe(undefined)
  begin(state, step)
  expect(display(state)).toBe(undefined)
  expect(isMainRequest(state, url, init)).toBe(true)
  expect(answered(state, sent(state), reply)).toBe(undefined)
  finish(state, step)
  expect(display(state)).toBe('Serving ⚠️ gpt-6.1-sol · codex · requested claude-opus-5-5')
  expect(init).toEqual(request())
  expect(reply).toEqual(response('codex/gpt-6.1-sol'))
})

test('toasts only actual model/account transitions and never reveal email identities', () => {
  const state = tracker()
  begin(state, step)
  expect(answered(state, sent(state), response('codex/gpt-6.1-sol'))).toBe(undefined)
  expect(answered(state, sent(state), response('codex/gpt-6.1-sol'))).toBe(undefined)
  const toast = answered(state, sent(state), response('user@example.com/' + model))
  expect(toast).toBe(`Serving changed: ${model} · Anthropic · account ${parseServing('user@example.com/' + model)?.account}`)
  expect(toast).not.toContain('user@example.com')
  expect(display(state)).toContain('account account-')
  expect(answered(state, sent(state), response('backup@example.com/' + model))).toContain('Serving changed:')
})

test('title, count, no-tools, malformed and subagent calls cannot establish main attribution', () => {
  const state = tracker()
  expect(isMainRequest(state, url, request())).toBe(false)
  begin(state, step)
  expect(isMainRequest(state, url, request({ model: 'claude-haiku-4-5' }))).toBe(false)
  expect(isMainRequest(state, url, request({ tools: [] }))).toBe(false)
  expect(isMainRequest(state, url, request({ tools: undefined }))).toBe(false)
  expect(isMainRequest(state, url + '/count_tokens', request())).toBe(false)
  expect(isMainRequest(state, url, { ...request(), headers: { 'X-Claude-Code-Agent-Id': '[redacted]' } })).toBe(false)
  expect(isMainRequest(state, url, { ...request(), headers: { 'x-claude-code-parent-agent-id': '[redacted]' } })).toBe(false)
  expect(isMainRequest(state, url, { method: 'POST', body: '{' })).toBe(false)
  finish(state, step)
  begin(state, { ...step, agentId: 'child' })
  expect(isMainRequest(state, url, request())).toBe(false)
  expect(display(state)).toBe(undefined)
})

test('malformed metadata never shows the previous confirmation', () => {
  const state = tracker()
  begin(state, step)
  answered(state, sent(state), response('codex/gpt-6.1-sol'))
  answered(state, sent(state), response('garbage'))
  expect(display(state)).toBe(undefined)
  for (const value of ['bad\nheader/forged', 'codex/', '/model', 'account/model/extra', 'x'.repeat(513)]) {
    expect(parseServing(value)).toBe(undefined)
    answered(state, sent(state), response(value))
    expect(display(state)).toBe(undefined)
  }
})

test('retry HTTP/network failures clear current; successful retry wins; late sends ignored', () => {
  const state = tracker()
  begin(state, step)
  answered(state, sent(state), response('codex/gpt-6.1-sol'))
  answered(state, sent(state), response(undefined, 429))
  expect(display(state)).toBe(undefined)
  const old = sent(state), current = sent(state)
  answered(state, old, response('codex/stale'))
  expect(display(state)).toBe(undefined)
  answered(state, current, response('kimi/kimi-k3.1-pro'))
  expect(display(state)).toContain('Serving ⚠️ kimi-k3.1-pro · kimi')
  answered(state, sent(state))
  expect(display(state)).toBe(undefined)
})

test('simultaneous same-model agent/main is ambiguous even without lineage headers', () => {
  const state = tracker(), agent = { ...step, agentId: 'child' }
  begin(state, step)
  begin(state, agent)
  expect(isMainRequest(state, url, request())).toBe(false)
  finish(state, agent)
  expect(isMainRequest(state, url, request())).toBe(true)
  finish(state, step)
  expect(isMainRequest(state, url, request())).toBe(false)
})

test('bare Codex family aliases match the canonical response', () => {
  const state = tracker()
  begin(state, { ...step, model: 'sol[1m]' })
  answered(state, sent(state), response('codex/gpt-6.1-sol'))
  expect(display(state)).toBe('Serving gpt-6.1-sol · codex')
})

test('model switch clears the row and ignores stale in-flight answers', () => {
  const state = tracker()
  begin(state, step)
  answered(state, sent(state), response('codex/gpt-6.1-sol'))
  const ticket = sent(state)
  expect(display(state)).toBe(undefined)
  reset(state, 'glm-5.4')
  answered(state, ticket, response('codex/stale'))
  expect(display(state)).toBe(undefined)
  reset(state, 'unknown', true)
  expect(display(state)).toBe(undefined)
})

test('a headerless success does not prove the serving model', () => {
  const state = tracker()
  begin(state, step)
  answered(state, sent(state), response('codex/gpt-6.1-sol'))
  expect(answered(state, sent(state), response())).toBe(undefined)
  expect(display(state)).toBe(undefined)
})

test('real model substitutions warn even for bare aliases; equivalent spellings render once', () => {
  for (const [request, header, match] of [
    ['astra-fast[1M]', 'codex/gpt-6.2-astra', true], ['gpt-6.2-sol-fast', 'codex/gpt-6.2-sol', true],
    ['gpt-6.2-astra', 'codex/astra', true], ['astra', 'codex/gpt-6.2-sol', false], ['gpt-6.1-sol', 'codex/gpt-6.2-sol', false],
    ['fable', 'user@example.com/claude-fable-5-2', true], ['fable', 'codex/gpt-6.2-sol', false],
    ['claude-fable-5-2', 'user@example.com/claude-fable-5-1', false],
    ['claude-haiku-4-5', 'user@example.com/claude-haiku-4-5-20251001', true],
    ['claude-haiku-4-5-20251001', 'user@example.com/claude-haiku-4-5-20251101', false],
    ['kimi-k3.1-pro', 'kimi/k3.1-pro', true], ['cursor-cli:composer-2.5', 'cursor-cli/composer-2.5', true],
  ] as const) {
    const state = tracker()
    begin(state, { ...step, model: request })
    answered(state, sent(state), response(header))
    const text = display(state)
    expect(text?.includes('⚠️')).toBe(!match)
    expect(text?.includes('requested ')).toBe(!match)
  }
})

test('a spelling change alone is not a serving-change toast', () => {
  const state = tracker()
  begin(state, { ...step, model: 'astra-fast' })
  answered(state, sent(state), response('codex/astra'))
  expect(answered(state, sent(state), response('codex/gpt-6.2-astra'))).toBe(undefined)
  expect(answered(state, sent(state), response('codex/gpt-6.2-sol'))).toContain('⚠️')
})

test('same model shows the name once; a different model gets a warning', () => {
  const state = tracker()
  begin(state, step)
  answered(state, sent(state), response('user@example.com/' + model))
  expect(display(state)).toMatch(new RegExp(`^Serving ${model} · Anthropic · account account-[0-9a-f]+$`))
  expect(display(state)).not.toContain('⚠️')
  expect(display(state)?.split(model).length).toBe(2)
  answered(state, sent(state), response('zai/glm-5.4'))
  expect(display(state)).toBe(`Serving ⚠️ glm-5.4 · zai · requested ${model}`)
})
