export type AppRoute = 'chat' | 'tokens' | 'device' | 'bots' | 'ticket'

export const ROUTE_PATHS: Record<AppRoute, string> = {
  chat: '/',
  ticket: '/ticket',
  tokens: '/tokens',
  device: '/device/confirm',
  bots: '/bots',
}

// Device confirmation mounts as its own route and component in S2-1c; it must
// stay separate from TokenManagement. Unknown paths keep falling back to chat.
export function parseRoute(pathname: string): AppRoute {
  const path = pathname.split(/[?#]/, 1)[0] ?? ''
  if (path === ROUTE_PATHS.ticket) return 'ticket'
  if (path === ROUTE_PATHS.tokens || path.startsWith(`${ROUTE_PATHS.tokens}/`)) return 'tokens'
  if (path === ROUTE_PATHS.device || path.startsWith(`${ROUTE_PATHS.device}/`)) return 'device'
  if (path === ROUTE_PATHS.bots || path.startsWith(`${ROUTE_PATHS.bots}/`)) return 'bots'
  return 'chat'
}
