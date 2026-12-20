export type AppRoute = 'chat' | 'tokens' | 'device'

export const ROUTE_PATHS: Record<AppRoute, string> = {
  chat: '/',
  tokens: '/tokens',
  device: '/device/confirm',
}

// Device confirmation mounts as its own route and component in S2-1c; it must
// stay separate from TokenManagement.
export function parseRoute(pathname: string): AppRoute {
  const path = pathname.split(/[?#]/, 1)[0] ?? ''
  if (path === ROUTE_PATHS.tokens || path.startsWith(`${ROUTE_PATHS.tokens}/`)) return 'tokens'
  if (path === ROUTE_PATHS.device || path.startsWith(`${ROUTE_PATHS.device}/`)) return 'device'
  return 'chat'
}
