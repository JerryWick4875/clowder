import { expect, test } from 'vitest'
import { parseRoute, ROUTE_PATHS } from '../src/routes'

test('device confirmation remains an independent route', () => {
  expect(parseRoute(ROUTE_PATHS.device)).toBe('device')
  expect(parseRoute(`${ROUTE_PATHS.device}?user_code=ABCD-EFGH`)).toBe('device')
  expect(parseRoute(ROUTE_PATHS.tokens)).toBe('tokens')
})
