// Accept only canonical dotted decimal IPv4, as exposed by location.host.
export function lanAddress(host: string) {
  if (!/^\d+\.\d+\.\d+\.\d+(?::\d+)?$/.test(host)) return null
  const [ip = '', port = '80'] = host.split(':')
  const octets = ip.split('.').map(Number)
  if (octets.join('.') !== ip || octets.some(value => value > 255) ||
      String(Number(port)) !== port || Number(port) < 1 || Number(port) > 65535) return null
  const [a, b = 0] = octets
  if (a === 127 || a === 10 || (a === 192 && b === 168) ||
      (a === 172 && b >= 16 && b <= 31)) return { ip, port: Number(port) }
  return null
}

export async function checkLanWeb(host: string, signal: AbortSignal) {
  const address = lanAddress(host)
  if (!address) throw new Error('Invalid LAN address')
  const response = await fetch('/api/lan-web', {
    credentials: 'omit', mode: 'same-origin', redirect: 'error', cache: 'no-store', signal,
  })
  if (response.status !== 200 || response.redirected ||
      response.headers.get('content-type')?.split(';')[0]?.trim().toLowerCase() !== 'application/json') {
    throw new Error('LAN Web unavailable')
  }
  const data: unknown = await response.json()
  if (!data || typeof data !== 'object' || !('http' in data) || data.http !== true ||
      !('https_port' in data) || Object.keys(data).length !== 2) throw new Error('Invalid LAN response')
  const port = data.https_port
  if (port === null) return null
  if (typeof port !== 'number' || !Number.isInteger(port) || port < 1 || port > 65535 ||
      port === address.port) throw new Error('Invalid HTTPS port')
  return `https://${address.ip}:${port}`
}
