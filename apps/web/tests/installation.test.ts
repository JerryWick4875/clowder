import { configureInstallation } from '../src/installation'
import { readFileSync } from 'node:fs'
import { expect, test } from 'vitest'

test('主屏入口使用同源图标，以独立窗口从根路径启动', () => {
  const html = new DOMParser().parseFromString(readFileSync('index.html', 'utf8'), 'text/html')
  configureInstallation(html, 'https:')
  const href = html.querySelector('link[rel="manifest"]')?.getAttribute('href')
  expect(href).toBe('/manifest.webmanifest')
  const manifest = JSON.parse(readFileSync(`public${href}`, 'utf8'))
  expect(manifest).toMatchObject({
    name: 'Clowder',
    short_name: 'Clowder',
    id: '/',
    start_url: '/',
    scope: '/',
    display: 'standalone',
  })
  for (const size of [192, 512]) {
    const src = `/clowder-${size}.png`
    expect(manifest.icons).toContainEqual(expect.objectContaining({
      src, sizes: `${size}x${size}`, type: 'image/png',
    }))
    const png = readFileSync(`public${src}`)
    expect(png.readUInt32BE(16)).toBe(size)
    expect(png.readUInt32BE(20)).toBe(size)
  }
})

test('局域网 HTTP 不提供主屏安装清单', () => {
  const html = new DOMParser().parseFromString(readFileSync('index.html', 'utf8'), 'text/html')
  configureInstallation(html, 'http:')
  expect(html.querySelector('link[rel="manifest"]')).toBeNull()
})
