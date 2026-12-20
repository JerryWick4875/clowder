import { useEffect, useRef, useState } from 'react'
import { Button, Input } from '@clowder/ui'
import styles from './DeviceConfirmation.module.css'

interface DeviceDetails { user_code: string; client_name: string; scopes: string[]; expires_at: number; status: string }

function errorMessage(error: string | undefined) {
  switch (error) {
    case 'invalid_csrf': case 'cross_origin': return '页面会话已变化，请刷新后重试。'
    case 'device_code_expired': return '设备码已过期，请重新发起绑定。'
    case 'device_code_unavailable': return '设备码已处理，不能再次操作。'
    case 'device_code_not_found': return '找不到此设备码，请确认输入无误。'
    case 'invalid_user_code': return '用户设备码格式不正确，请重新输入。'
    case 'token_limit_reached': return '当前账号的外部 token 数量已达上限。'
    case 'too_many_attempts': return '操作过于频繁，请稍后重试。'
    case 'forbidden': return '当前账号没有确认此绑定所需的能力。'
    default: return '服务暂时不可用，请稍后重试。'
  }
}

export function DeviceConfirmation({ csrfToken, onSessionExpired }: { csrfToken: string; onSessionExpired: () => void }) {
  const [userCode, setUserCode] = useState('')
  const [details, setDetails] = useState<DeviceDetails | null>(null)
  const [message, setMessage] = useState('')
  const [busy, setBusy] = useState(false)
  const [terminal, setTerminal] = useState(false)
  const mounted = useRef(true)

  useEffect(() => () => { mounted.current = false }, [])

  async function lookup() {
    const normalized = userCode.trim().toUpperCase()
    setUserCode(normalized)
    setDetails(null)
    if (!/^[ABCDEFGHJKLMNPQRSTUVWXYZ2-9]{4}-[ABCDEFGHJKLMNPQRSTUVWXYZ2-9]{4}$/.test(normalized)) { setMessage('请输入形如 ABCD-EFGH 的设备码。'); return }
    setMessage('')
    setBusy(true)
    try {
      const response = await fetch(`/api/device/flow?user_code=${encodeURIComponent(normalized)}`, { credentials: 'same-origin' })
      if (!mounted.current) return
      if (response.status === 401) { onSessionExpired(); return }
      const body = await response.json().catch(() => ({})) as DeviceDetails & { error?: string }
      if (!response.ok) { setDetails(null); setMessage(errorMessage(body.error)); return }
      setDetails(body)
      setMessage(body.status === 'pending' ? '' : statusMessage(body.status))
    } catch { if (mounted.current) setMessage('服务暂时不可用，请稍后重试。') } finally { if (mounted.current) setBusy(false) }
  }

  async function decide(decision: 'approve' | 'deny') {
    if (!details || terminal) return
    setBusy(true); setMessage('')
    try {
      const response = await fetch('/api/device/flow/confirm', { method: 'POST', credentials: 'same-origin', headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken }, body: JSON.stringify({ user_code: details.user_code, decision }) })
      if (!mounted.current) return
      if (response.status === 401) { onSessionExpired(); return }
      const body = await response.json().catch(() => ({})) as { status?: string; error?: string }
      if (!response.ok) { setMessage(errorMessage(body.error)); return }
      setTerminal(true); setMessage(body.status === 'approved' ? '已确认。CLI 将收到授权。' : '已拒绝此设备绑定。')
    } catch { if (mounted.current) setMessage('服务暂时不可用，请稍后重试。') } finally { if (mounted.current) setBusy(false) }
  }

  function statusMessage(status: string) {
    switch (status) {
      case 'expired': return '此设备码已过期，请重新发起绑定。'
      case 'cancelled': return '此设备绑定已取消。'
      case 'denied': return '此设备绑定已被拒绝。'
      case 'approved': case 'consumed': return '此设备绑定已处理，不能再次操作。'
      default: return '此设备绑定当前不可操作。'
    }
  }

  return <main aria-label="CLI 设备确认" className={styles.page}>
    <section className={styles.panel}>
      <h1>确认 CLI 设备绑定</h1>
      <p className={styles.note}>输入 CLI 显示的用户设备码。设备码不会写入地址栏或浏览器存储。</p>
      <Input label="用户设备码" value={userCode} onChange={(event) => { setUserCode(event.target.value); setDetails(null); setMessage('') }} autoComplete="off" disabled={busy || terminal} />
      <Button onClick={() => void lookup()} busy={busy} disabled={busy || terminal}>查看请求</Button>
      {details && <dl className={styles.meta}>
        <dt>客户端</dt><dd>{details.client_name}</dd>
        <dt>请求权限</dt><dd>{details.scopes.join(', ')}</dd>
        <dt>有效期</dt><dd>{new Date(details.expires_at * 1000).toLocaleString()}</dd>
      </dl>}
      {message && <p role={terminal ? 'status' : 'alert'} className={terminal ? undefined : styles.error}>{message}</p>}
      {details && <div className={styles.actions}>
        <Button variant="primary" busy={busy} disabled={busy || terminal || details.status !== 'pending'} onClick={() => void decide('approve')}>确认绑定</Button>
        <Button variant="danger" busy={busy} disabled={busy || terminal || details.status !== 'pending'} onClick={() => void decide('deny')}>拒绝</Button>
      </div>}
    </section>
  </main>
}
