import { useState } from 'react'
import { ChoiceSelect, Switch, useDocumentTheme } from '@clowder/ui'
import styles from './App.module.css'

const examples = [
  { value: 'one', device: 'studio', account: 'ops', system: 'macOS' },
  { value: 'two', device: 'atlas-lab', account: 'ops', system: 'Linux' },
  {
    value: 'three',
    device: 'office-pc',
    account: 'helper',
    system: 'Windows',
    disabledReason: '离线',
  },
]
const options = examples.map(({ value, device, account, system, disabledReason }) => ({
  value,
  label: device,
  detail: account + ' · ' + system,
  disabledReason,
}))

export function App() {
  const [dark, setDark] = useState(false)
  const [value, setValue] = useState(options[0]?.value ?? null)
  const target = examples.find((item) => item.value === value)

  useDocumentTheme(dark ? 'dark' : 'light')

  return (
    <div className={styles.page}>
      <header className={styles.bar}>
        <div className={styles.brand}>
          <svg width="30" height="30" viewBox="0 0 32 32" fill="currentColor" aria-hidden="true">
            <path d="M3 5q0-3 3-1l6 4h8l6-4q3-2 3 1v14q0 10-13 10T3 19Z" />
            <path
              d="M11 16v3m10-3v3"
              stroke="var(--surface)"
              strokeWidth="3"
              strokeLinecap="round"
            />
          </svg>
          Clowder
        </div>
        <Switch label="深色模式" checked={dark} onCheckedChange={setDark} />
      </header>
      <main className={styles.content}>
        <div className={styles.eyebrow}>
          Web 工作台 <span>示例</span>
        </div>
        <h1>选择运行环境</h1>
        <p>每个运行环境对应一台设备和该设备上的一个系统账号。</p>
        <div className={styles.panel}>
          <ChoiceSelect label="运行环境" options={options} value={value} onChange={setValue} />
          <div role="status" className={styles.target}>
            <span>当前目标</span>
            <code>{target ? target.account + '@' + target.device : '未选择'}</code>
          </div>
        </div>
        <p className={styles.note}>仅使用示例数据，未连接真实设备。</p>
      </main>
    </div>
  )
}
