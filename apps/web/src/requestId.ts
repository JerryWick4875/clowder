// Keep the browser's secure random source even if the global is later replaced.
const randomSource = globalThis.crypto

export function newRequestId(): string {
  try {
    const id = globalThis.crypto?.randomUUID?.()
    if (id && /^[a-zA-Z0-9_-]{1,200}$/.test(id)) return id
  } catch {
    // Some browsers expose randomUUID but reject it outside a secure context.
  }
  const bytes = randomSource.getRandomValues(new Uint8Array(16))
  return Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('')
}
