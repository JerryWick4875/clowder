import { createContext, useContext, useEffect, useLayoutEffect, useState, type ReactNode } from 'react'
import { Button } from '@clowder/ui'
import styles from './App.module.css'

const actions = { just_check_v1: '检查', candidate_push_v1: '推送', review_v1: '独立审核' }

const outcomes = {
  cancelled: '已取消排队，未派发',
  acquired: '已取得执行权，无法取消。任务将继续运行。',
  uncertain: '已取得执行权，无法取消。结束待核对，名额保留。',
  ended: '已取得过执行权并已结束，无法取消。',
  not_dispatched: '请求已失效，未派发。',
}

interface Sample {
  sampled_ms: number
  cpu_idle_percent: number
  memory_kib: number
  disk_kib: number
}

export interface ResourceStatus {
  sample?: Sample | null
  active: number
  holder: { number: number; kind: keyof typeof actions; elapsed_ms: number; uncertain: boolean } | null
  latest: { request_id: string; wait_ms: number; elapsed_ms: number | null; ended: boolean; cancelled?: boolean } | null
  cancellation?: keyof typeof outcomes
}

// All queues under one binding invalidate samples together. Keep their receipts independent.
const SampleAccess = createContext<{ epoch: number | null; invalidate: () => void } | null>(null)

export function ResourceScope({ connected, children }: { connected: boolean; children: ReactNode }) {
  const [epoch, setEpoch] = useState(0)
  useLayoutEffect(() => {
    if (!connected) setEpoch(current => current + 1)
  }, [connected])

  function invalidate() {
    if (connected) setEpoch(current => current === epoch ? current + 1 : current)
  }
  return <SampleAccess.Provider value={{ epoch: connected ? epoch : null, invalidate }}>
    {children}
  </SampleAccess.Provider>
}

export function useResourceStatus() {
  const access = useContext(SampleAccess)
  const [saved, setSaved] = useState<{ epoch: number | null; value?: ResourceStatus }>()
  // Capture the epoch at request start. Even a successful reply arriving after
  // reconnection may only update the queue, never revive the old observation.
  function record(value: ResourceStatus | undefined, action: 'history' | 'confirm' | 'inspect' | 'cancel',
    cancellation?: keyof typeof outcomes, request?: string) {
    if (action === 'cancel' && request !== undefined) {
      if (!value || !cancellation || !Object.hasOwn(outcomes, cancellation) || !request ||
        value.latest?.request_id !== request || (cancellation === 'cancelled') !== (value.latest.cancelled === true)) throw new Error()
      value = { ...value, cancellation }
    }
    if (!value || (action === 'history' && !value.sample)) access?.invalidate()
    setSaved({ value, epoch: access?.epoch ?? null })
  }
  const value = saved?.value
  const stale = value?.sample && (access?.epoch == null || saved?.epoch !== access.epoch)
  return [stale ? { ...value, sample: null } : value, record] as const
}

function elapsed(ms: number) {
  return ms < 1000 ? ms + ' 毫秒' : Math.floor(ms / 1000) + ' 秒'
}

function capacity(kib: number) {
  if (kib < 1024) return kib + ' KiB'
  if (kib < 1024 ** 2) return +(kib / 1024).toFixed(1) + ' MiB'
  return +(kib / 1024 ** 2).toFixed(1) + ' GiB'
}

function DeviceSample({ sample }: { sample: Sample | null }) {
  const [expired, setExpired] = useState(false)
  useEffect(() => {
    if (!sample) return
    const timer = setTimeout(() => setExpired(true), 30_000)
    return () => clearTimeout(timer)
  }, [sample])
  if (!sample || sample.cpu_idle_percent > 100 || sample.sampled_ms > 8.64e15 ||
      ![sample.sampled_ms, sample.cpu_idle_percent, sample.memory_kib, sample.disk_kib]
        .every(n => Number.isSafeInteger(n) && n >= 0)) {
    return <p className={styles.note}>设备资源未知 · 同宿主限制未知</p>
  }
  return <div>
    <div>Linux 采集于 {new Date(sample.sampled_ms).toLocaleString('zh-CN')} · 同宿主限制未知</div>
    {expired ? <span>采样已过期，请重新查询记录。</span> :
      <div>CPU 空闲 {sample.cpu_idle_percent}% · 可用内存 {capacity(sample.memory_kib)} · 工作树磁盘可用 {capacity(sample.disk_kib)}</div>}
  </div>
}

export function ResourceQueue({ value, onCancel }: { value?: ResourceStatus; onCancel?: () => void }) {
  if (!value) return null
  const { active, holder, latest, sample } = value
  return <div className={styles.panel}>
    {sample !== undefined && <DeviceSample key={sample?.sampled_ms} sample={sample} />}
    <strong>开发任务 {active} · 设备重任务 {holder ? 1 : 0}/1</strong>
    {holder && <div>#{holder.number} · {actions[holder.kind]} · 已占用 {elapsed(holder.elapsed_ms)}
      {holder.uncertain && ' · 结束待核对，名额保留'}</div>}
    {latest && <div role="status">最近请求 {latest.request_id}
      <div>{latest.elapsed_ms === null
        ? latest.cancelled ? '已取消' : latest.ended ? '未派发，请重新核对' : '排队中'
        : latest.ended ? '已释放名额' : '占用中'} · 等待 {elapsed(latest.wait_ms)}
        {latest.elapsed_ms !== null && ' · 占用 ' + elapsed(latest.elapsed_ms)}</div>
      {value.cancellation && <strong>{outcomes[value.cancellation]}</strong>}
    </div>}
    {onCancel && !value.cancellation && latest?.elapsed_ms === null && latest.ended === false && !latest.cancelled &&
      <div><Button onClick={onCancel}>取消排队</Button></div>}
  </div>
}
