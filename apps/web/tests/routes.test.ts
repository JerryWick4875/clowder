import { expect, test } from 'vitest'
import { parseRoute, ROUTE_PATHS } from '../src/routes'

test('device confirmation remains an independent route', () => {
  expect(parseRoute(ROUTE_PATHS.device)).toBe('device')
  expect(parseRoute(`${ROUTE_PATHS.device}?user_code=ABCD-EFGH`)).toBe('device')
  expect(parseRoute(ROUTE_PATHS.tokens)).toBe('tokens')
})

test('routes_include_bots_and_fallback_unknown_paths_to_chat', () => {
  expect(ROUTE_PATHS.bots).toBe('/bots')
  expect(parseRoute(ROUTE_PATHS.bots)).toBe('bots')
  expect(parseRoute('/bots/bot_ops')).toBe('bots')
  expect(parseRoute('/bots/?tab=all#top')).toBe('bots')
  // Unknown paths keep falling back to the chat route instead of throwing.
  expect(parseRoute('/')).toBe('chat')
  expect(parseRoute('/unknown')).toBe('chat')
  expect(parseRoute('/bots-something')).toBe('chat')
  expect(parseRoute('/api/bots')).toBe('chat')
  expect(parseRoute('')).toBe('chat')
})
