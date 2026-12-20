export type AppRoute = 'chat' | 'tokens'

export const ROUTE_PATHS: Record<AppRoute, string> = {
  chat: '/',
  tokens: '/tokens',
}

// Device confirmation mounts as its own route and component in S2-1c; it must
// stay separate from TokenManagement.
export function parseRoute(pathname: string): AppRoute {
  return pathname === ROUTE_PATHS.tokens || pathname.startsWith(`${ROUTE_PATHS.tokens}/`)
    ? 'tokens'
    : 'chat'
}
