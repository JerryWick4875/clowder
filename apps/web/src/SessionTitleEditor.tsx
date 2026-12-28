import { Button, Textarea } from '@clowder/ui'
import { useLayoutEffect, useRef, useState } from 'react'
import { readJsonBody } from './botChatContract'
import styles from './App.module.css'

export type SessionOrganization = { title: string | null; pinned?: boolean; archived?: boolean; revision: number }

export function parseOrganization(value: unknown): SessionOrganization | undefined {
  if (!value || typeof value !== 'object' || !('title' in value) || !('revision' in value)) return
  const { title, revision } = value
  const pinned = 'pinned' in value && typeof value.pinned === 'boolean' ? value.pinned : undefined
  const archived = 'archived' in value && typeof value.archived === 'boolean' ? value.archived : undefined
  if ((title === null || typeof title === 'string') && typeof revision === 'number' &&
    Number.isSafeInteger(revision) && revision >= 0) return { title, pinned, archived, revision }
}

export type TitleEdit = { id: string; organization: SessionOrganization }

export function SessionTitleEditor({ edit, csrfToken, onExpired, refresh, update, close }: {
  edit: TitleEdit
  csrfToken: string
  onExpired: () => void
  refresh: (signal: AbortSignal) => Promise<SessionOrganization | undefined>
  update: (organization: SessionOrganization) => void
  close: () => void
}) {
  const dialog = useRef<HTMLDialogElement>(null)
  const [base, setBase] = useState(edit.organization)
  const [draft, setDraft] = useState(base.title ?? '')
  const [conflict, setConflict] = useState(false)
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  useLayoutEffect(() => {
    const element = dialog.current!
    element.showModal()
    return () => element.close()
  }, [])

  async function submit() {
    if (busy) return
    setBusy(true)
    setError('')
    try {
      const signal = AbortSignal.timeout(30_000)
      if (conflict) {
        const latest = await refresh(signal)
        if (!latest) {
          setError('无法刷新标题，请重试。')
          return
        }
        setBase(latest)
        update(latest)
        setConflict(false)
        return
      }
      const response = await fetch('/api/sessions/' + encodeURIComponent(edit.id) + '/title', {
        method: 'POST', credentials: 'same-origin', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ title: draft, expected_revision: base.revision }),
      })
      if (response.status === 401) return onExpired()
      const body = await readJsonBody(response)
      if (response.status === 409) return setConflict(true)
      if (response.status === 403) return setError('保存未获授权，请重新登录。')
      if (response.status === 404) return setError('找不到会话，请刷新会话列表。')
      if (response.status === 400) return setError('标题需有可见内容，最多 80 个字符，不能包含换行或控制字符。')
      const saved = response.ok && parseOrganization(body)
      if (!saved || saved.revision !== base.revision + 1) {
        setError('无法确认保存结果，请重试。')
        return
      }
      update({ ...base, title: saved.title, revision: saved.revision })
      close()
    } catch {
      setError('无法连接服务器，请重试。')
    } finally {
      setBusy(false)
    }
  }

  return (
    <dialog ref={dialog} className={styles.titleEditor} aria-label="修改会话标题"
      onCancel={(event) => busy ? event.preventDefault() : close()}>
      <Textarea label="会话标题" rows={2} disabled={busy} value={draft} error={error}
        onChange={(event) => { setDraft(event.target.value); setError('') }} />
      <p className={styles.note}>最多 80 个字符。清空并保存可恢复首条消息摘要。</p>
      {conflict && <p role="alert">会话已在别处更新。请刷新标题，核对后再保存。</p>}
      {base.revision !== edit.organization.revision && <p role="status">当前标题为「{base.title ?? '未命名'}」</p>}
      <div className={styles.statusRow}>
        <Button disabled={busy} onClick={close}>取消</Button>
        <Button variant="primary" busy={busy} onClick={submit}>{conflict ? '刷新标题' : '保存标题'}</Button>
      </div>
    </dialog>
  )
}
