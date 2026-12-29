export function configureInstallation(page: Document, protocol: string) {
  if (protocol !== 'https:') return
  const link = page.createElement('link')
  link.rel = 'manifest'
  link.href = '/manifest.webmanifest'
  page.head.append(link)
}
