import styles from './App.module.css'

const actions = { just_check_v1: '检查', candidate_push_v1: '推送', review_v1: '独立审核' }

export interface ResourceStatus {
  active: number
  holder: { number: number; kind: keyof typeof actions; elapsed_ms: number; uncertain: boolean } | null
  latest: { request_id: string; wait_ms: number; elapsed_ms: number | null; ended: boolean } | null
}

function elapsed(ms: number) {
  return ms < 1000 ? ms + ' 毫秒' : Math.floor(ms / 1000) + ' 秒'
}

export function ResourceQueue({ value }: { value?: ResourceStatus }) {
  if (!value) return null
  const { active, holder, latest } = value
  return <div role="status" className={styles.panel}>
    <strong>开发任务 {active} · 设备重任务 {holder ? 1 : 0}/1</strong>
    {holder && <div>#{holder.number} · {actions[holder.kind]} · 已占用 {elapsed(holder.elapsed_ms)}
      {holder.uncertain && ' · 结束待核对，名额保留'}</div>}
    {latest && <div>最近请求 {latest.request_id}
      <div>{latest.elapsed_ms === null
        ? latest.ended ? '未派发，请重新核对' : '排队中'
        : latest.ended ? '已释放名额' : '占用中'} · 等待 {elapsed(latest.wait_ms)}
        {latest.elapsed_ms !== null && ' · 占用 ' + elapsed(latest.elapsed_ms)}</div>
    </div>}
  </div>
}
