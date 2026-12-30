import { useLayoutEffect, useRef, useState } from 'react'
import { Button, Input } from '@clowder/ui'
import { newRequestId } from './requestId'
import styles from './App.module.css'
import css from './TicketPreview.module.css'

interface Check { request_id: string; head: string; tree: string; manifest: string }
interface Props {
  repo: string
  revision: string
  number: number
  task: string
  bound: string
  onSaved: () => void
  history: Check[]
  current?: Check
  csrfToken: string
  revalidate: (signal: AbortSignal) => Promise<boolean>
}
const kinds = { ui: '界面与交互', api: '后端与 API', cli: '命令行', ci: 'CI 工作流', docs: '纯文档', internal: '无行为变化' }
const commands = ['just check', 'cargo test --locked -p clowder-server', 'cargo test --locked -p clowder-daemon', 'npm test --workspace @clowder/web']
const fields = { summary: '改动摘要', verifier: '验证人或工具与模型', environment: '验证环境', data: '隔离数据与清理',
  boundary: '边界检查及已知问题', before: '变更前证据或新增说明', after: '变更后证据', waiver: '免行为验证理由' }
const ciFields = { trigger: '触发方式', run: '本次运行编号或链接', baseline: '基线运行编号或链接', negative: '负向用例和实际拦截结果' }
const details = { action: '场景与操作', expected: '预期结果', actual: '实际结果', evidence: '证据来源或阻塞原因' }
const shots = { baseline: '变更前或入口截图', candidate: '变更后截图' }
const keys = <T extends object>(obj: T) => Object.keys(obj) as (keyof T)[]
type Attachment = { sha256: string; confirmed: boolean }
type Item = Record<keyof typeof details | 'result', string>
type CiEvidence = Record<keyof typeof ciFields | 'negative_result', string> & { new_workflow: boolean }
type Draft = Record<keyof typeof fields | 'command' | 'boundary_result', string> & {
  ci: CiEvidence | null
  kind: keyof typeof kinds
  items: Item[]
  baseline: Attachment | null
  candidate: Attachment | null
}
type Proof = {
  criteria: string[]
  owner: string
  branch: string
  base: string
  draft: Draft
  check: Check & { report: { exit_code: number; elapsed_ms: number
    summary: { suites: { unit: string; passed: number; failed: number; ignored: number }[] } } }
  results: string[]
  gaps: string[]
  complete: boolean
  overall: string
}
type View = Check & {
  repo: string
  number: number
  task_id: string
  bound_request: string
  revision: string
  check_request: string
  criteria: string[]
  digest: string
  previous: string | null
  confirmation?: string
  expired?: boolean
  proof?: Proof
  archive?: [string, Proof] | null
}

function emptyCi(): CiEvidence {
  return { new_workflow: false, trigger: '', run: '', baseline: '', negative: '', negative_result: 'BLOCKED' }
}

function fresh(criteria: string[]): Draft {
  return { kind: 'ui', summary: '', verifier: '', environment: '', data: '', boundary: '', before: '', after: '',
    waiver: '', command: '', baseline: null, candidate: null, boundary_result: 'BLOCKED', ci: null,
    items: criteria.map(() => ({ result: 'BLOCKED', action: '', expected: '', actual: '', evidence: '' })) }
}

function Verdict({ label, value, onChange }: { label: string; value: string; onChange: (value: string) => void }) {
  return <label>{label}　<select value={value} onChange={e => onChange(e.target.value)}>
    <option>BLOCKED</option><option>PASS</option><option>FAIL</option>
  </select></label>
}

function CiFields({ repo, ci, update }: { repo: string; ci: CiEvidence; update: (ci: CiEvidence) => void }) {
  return <fieldset className={css.approvals}>
    <legend>CI 运行证据</legend>
    <div>仅填 {repo} 的运行编号或完整 GitHub Actions 运行链接。请核实成功路径及必需步骤。</div>
    <label><input type="checkbox" checked={ci.new_workflow} onChange={e =>
      update({ ...ci, new_workflow: e.target.checked, baseline: '' })} /> 新增工作流，无基线运行</label>
    {keys(ciFields).filter(k => k !== 'baseline' || !ci.new_workflow).map(k =>
      <Input key={k} label={ciFields[k]} maxLength={240} autoComplete="off" value={ci[k]}
        onChange={e => update({ ...ci, [k]: e.target.value })} />)}
    <Verdict label="负向用例结论" value={ci.negative_result} onChange={negative_result => update({ ...ci, negative_result })} />
  </fieldset>
}

export function Screenshot({ label, onChange, value, expected }: {
  label: string; onChange: (value: Attachment | null, src?: string) => void; value?: Attachment | null; expected?: string
}) {
  const [src, setSrc] = useState('')
  const [error, setError] = useState(false)
  const selection = useRef(0)
  useLayoutEffect(() => () => { selection.current++ }, [])
  async function choose(file?: File) {
    const turn = ++selection.current
    onChange(null)
    setSrc('')
    setError(false)
    if (!file) return
    try {
      if (file.type !== 'image/png' || file.size > 5 * 1024 * 1024) throw new Error()
      const bytes = await file.arrayBuffer()
      const header = new DataView(bytes)
      if (header.getUint32(0) !== 0x89504e47 || header.getUint32(4) !== 0x0d0a1a0a ||
        header.getUint32(16) * header.getUint32(20) > 40_000_000) throw new Error()
      const hash = await crypto.subtle.digest('SHA-256', bytes)
      const preview = new Image()
      preview.src = await new Promise<string>((resolve, reject) => {
        const reader = new FileReader()
        reader.onload = () => resolve(String(reader.result))
        reader.onerror = reject
        reader.readAsDataURL(new Blob([bytes], { type: 'image/png' }))
      })
      await preview.decode()
      if (turn !== selection.current) return
      const sha256 = Array.from(new Uint8Array(hash), b => b.toString(16).padStart(2, '0')).join('')
      if (expected && sha256 !== expected) throw new Error()
      setSrc(preview.src)
      onChange({ sha256, confirmed: false }, preview.src)
    } catch {
      if (turn === selection.current) setError(true)
    }
  }
  return <div className={css.shot}>
    <label>{label}<input type="file" accept="image/png" onChange={e => void choose(e.target.files?.[0])} /></label>
    {error && <p role="alert">{expected && '摘要不一致或'}无法预览。请选择不超过 5 MiB 和 4000 万像素的 PNG。</p>}
    {src && <img src={src} alt={label} />}
    {src && value && <>
      <small>SHA-256 {value.sha256}</small>
      <label><input type="checkbox" checked={value.confirmed}
        onChange={e => onChange({ ...value, confirmed: e.target.checked })} /> 已核对此图及元数据脱敏</label>
    </>}
  </div>
}

function Report({ proof, archived }: { proof: Proof; archived: boolean }) {
  const d = proof.draft
  const { report } = proof.check
  return <article className={css.approvals}>
    <strong>{archived ? '历史记录 · 仅供对照，本次待验' : '验收草稿'} · {kinds[d.kind]}</strong>
    <div>{proof.owner} · {proof.branch} · 基线 {proof.base}</div>
    <div>检查 {proof.check.request_id} · 提交 {proof.check.head}</div>
    <div>代码树 {proof.check.tree} · 清单摘要 {proof.check.manifest}</div>
    <div>just check · 退出码 {report.exit_code} · 耗时 {report.elapsed_ms} ms</div>
    {report.summary.suites.map(s => <div key={s.unit}>{s.unit} · {s.passed} 通过 · {s.failed} 失败 · {s.ignored} 忽略</div>)}
    {keys(fields).map(k => d[k] && <div key={k}>{fields[k]}　{d[k]}</div>)}
    <div>关键边界结论　{d.boundary_result ?? '待核对'}</div>
    {d.ci && <>
      {d.ci.new_workflow && <div>新增工作流，无基线运行</div>}
      {keys(ciFields).map(k => d.ci?.[k] && <div key={k}>{ciFields[k]}　{d.ci[k]}</div>)}
      <div>负向用例结论　{d.ci.negative_result}</div>
    </>}
    <div>复现命令　{d.command || '待填写'}</div>
    {d.items.map((item, i) => <div key={i}>
      <strong>{proof.criteria[i]} · {proof.results[i]}</strong>
      {keys(details).map(k => <div key={k}>{details[k]}　{item[k] || '待填写'}</div>)}
    </div>)}
    {keys(shots).map(k => d[k] && <div key={k}>{shots[k]} · {d[k].confirmed ? '已确认脱敏' : '未确认'} · 保存时待上传
      <div>SHA-256 {d[k].sha256}</div></div>)}
    {proof.gaps.length > 0 && <div>待验 · 缺少{proof.gaps.join('、')}</div>}
    <strong>{archived ? '当时结论' : '草稿总评'} · {proof.overall}</strong>
  </article>
}

export function ProofDraft({ repo, revision, number, task, bound, current, history, onSaved, csrfToken, revalidate }: Props) {
  const [view, setView] = useState<View>()
  const [draft, setDraft] = useState<Draft>()
  const [approved, setApproved] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const [submitted, setSubmitted] = useState('')
  const pending = useRef<AbortController | null>(null)
  useLayoutEffect(() => () => pending.current?.abort(), [])

  async function run(action: 'lookup' | 'inspect' | 'confirm' | 'archive', check = current) {
    if (pending.current || !check || (action === 'confirm' && (!approved || !view?.confirmation))) return
    const request = action === 'confirm' ? view!.request_id : newRequestId()
    const target = { repo, revision, number, task_id: task, bound_request: bound, request_id: request }
    const operation = action === 'inspect' ? { action, draft, digest: view?.digest, previous: view?.previous }
      : action === 'confirm' ? { action, confirmation: view?.confirmation } : { action }
    const controller = new AbortController()
    pending.current = controller
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(25_000)])
    setBusy(true)
    setApproved(false)
    setError('')
    if (action === 'confirm') setSubmitted(request)
    try {
      const response = await fetch('/api/github/proof', {
        method: 'POST', credentials: 'same-origin', redirect: 'error', signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken },
        body: JSON.stringify({ target, check_request: check.request_id, operation }),
      })
      if (response.status === 400 && action === 'inspect') {
        signal.throwIfAborted()
        setError('请只填简短脱敏摘要，去掉路径、凭据、特殊符号和首尾空格。' +
          (draft?.kind === 'ci' ? '运行编号或链接须指向本仓库，基线与本次运行须不同。' : ''))
        return
      }
      if (!response.ok) throw new Error()
      const data = await response.json() as View
      const record = action === 'archive' ? data.archive?.[1] : data.proof
      if (record && (record.check.request_id !== check.request_id || record.check.head !== check.head ||
        record.check.tree !== check.tree || record.check.manifest !== check.manifest ||
        record.criteria.length !== record.draft.items.length || record.results.length !== record.criteria.length ||
        (action !== 'archive' && JSON.stringify(record.criteria) !== JSON.stringify(data.criteria)))) throw new Error()
      if (keys(target).some(k => data[k] !== target[k]) || data.check_request !== check.request_id ||
        data.head !== check.head || data.tree !== check.tree || data.manifest !== check.manifest ||
        (action === 'inspect') !== !!data.confirmation ||
        (action === 'inspect' && (!record || data.digest !== view?.digest || data.previous !== view.previous)) ||
        (action !== 'archive' && (!data.criteria?.length || !data.digest)) ||
        (action === 'confirm' && (data.previous !== request || JSON.stringify(data.proof) !== JSON.stringify(view?.proof))) ||
        !await revalidate(signal)) throw new Error()
      signal.throwIfAborted()
      setView(data)
      if (action === 'confirm') onSaved()
      if (action === 'lookup') setDraft(data.proof?.draft ?? fresh(data.criteria))
      if (action === 'confirm' || action === 'archive') setDraft(undefined)
    } catch {
      if (!controller.signal.aborted) {
        setView(undefined)
        setDraft(undefined)
        setError('待验 · 请核对登录、票据、草稿和候选版本。保存结果不明时，请查询原记录，不要重复提交。')
      }
    } finally {
      if (!controller.signal.aborted) {
        pending.current = null
        setBusy(false)
      }
    }
  }

  const editing = draft && !view?.proof
  const waived = draft?.kind === 'docs' || draft?.kind === 'internal'
  const edit = () => {
    if (!view?.proof) return
    setDraft({ ...view.proof.draft, baseline: null, candidate: null })
    setView({ ...view, proof: undefined, confirmation: undefined })
    setApproved(false)
  }
  return <section className={css.approvals + ' ' + css.proof} aria-label="逐项验收">
    <h2>逐项验收 · run-and-prove</h2>
    <div>只保存当前检查的脱敏摘要。命令仅作记录，不执行或上传。重跑后需重新验收。</div>
    {busy && <div role="status">正在核对版本和证据…</div>}
    {submitted && <div>本次保存请求 {submitted}</div>}
    {error && <p role="alert" className={styles.error}>{error}</p>}
    {!busy && view && <>
      {view.archive === null && <div>此检查暂无历史草稿</div>}
      {view.archive && <><div>历史草稿 {view.archive[0]}</div><Report proof={view.archive[1]} archived /></>}
      {view.expired && <div>原票据已变化，旧结果失效，本次待验。</div>}
      {view.proof && <>
        <Report proof={view.proof} archived={false} />
        {view.confirmation ? <>
          <label><input type="checkbox" checked={approved} onChange={e => setApproved(e.target.checked)} />
            已核对候选、各项结论和脱敏内容，仅保存本次草稿</label>
          <Button variant="primary" disabled={!approved} onClick={() => void run('confirm')}>确认保存草稿</Button>
        </> : <div role="status">已保存 {view.previous} · {view.proof.complete
          ? '可交给独立发布动作核对，发布情况请另行查询' : '待验，请补齐证据或处理失败项'}</div>}
        <Button onClick={edit}>修改草稿并重新核对附件</Button>
      </>}
    </>}
    {editing && view && draft && <fieldset className={css.approvals} disabled={busy}>
      <legend>本次检查 {view.check_request}</legend>
      <div>候选 {view.head}</div>
      <label>改动类型　<select value={draft.kind} onChange={e => setDraft({ ...draft, kind: e.target.value as Draft['kind'],
        ci: e.target.value === 'ci' ? emptyCi() : null,
        before: '', after: '', waiver: '', environment: '', data: '', baseline: null, candidate: null })}>
        {keys(kinds).map(k => <option key={k} value={k}>{kinds[k]}</option>)}
      </select></label>
      {keys(fields).filter(k => waived ? !['environment', 'data', 'before', 'after'].includes(k) : k !== 'waiver')
        .map(k => <Input key={k} label={fields[k]} value={draft[k]} maxLength={160} autoComplete="off"
          onChange={e => setDraft({ ...draft, [k]: e.target.value })} />)}
      <Verdict label="关键边界结论" value={draft.boundary_result}
        onChange={boundary_result => setDraft({ ...draft, boundary_result })} />
      {draft.kind === 'ci' && <CiFields repo={repo} ci={draft.ci ?? emptyCi()} update={ci => setDraft({ ...draft, ci })} />}
      <label>复现命令　<select value={draft.command} onChange={e => setDraft({ ...draft, command: e.target.value })}>
        <option value="">待填写</option>{commands.map(c => <option key={c}>{c}</option>)}
      </select></label>
      {draft.items.map((item, i) => {
        const update = (key: keyof Item, value: string) => setDraft({ ...draft,
          items: draft.items.map((row, n) => n === i ? { ...row, [key]: value } : row) })
        return <fieldset key={i} className={css.approvals}>
          <legend>{view.criteria[i]}</legend>
          <Verdict label="结论" value={item.result} onChange={value => update('result', value)} />
          {keys(details).map(k => <Input key={k} label={details[k]} value={item[k]} maxLength={160}
            autoComplete="off" onChange={e => update(k, e.target.value)} />)}
        </fieldset>
      })}
      {!waived && <>
        <div>界面改动须附前后截图。PNG 仅在本机预览，保存 SHA-256 和脱敏确认。请自行保留原图。</div>
        {keys(shots).map(k => <Screenshot key={k} label={shots[k]} value={draft[k]}
          onChange={value => setDraft(old => old && { ...old, [k]: value })} />)}
      </>}
      <Button onClick={() => void run('inspect')}>预览验收草稿</Button>
    </fieldset>}
    {current && !editing && !view?.confirmation && <Button disabled={busy} onClick={() => void run('lookup')}>整理验收证据</Button>}
    {!current && <div>待验 · 请核对本次检查是否已经完成。</div>}
    {!editing && !view?.confirmation && history.length > 0 && <details>
      <summary>回看历史草稿</summary>
      {history.map(c => <Button key={c.request_id} disabled={busy} onClick={() => void run('archive', c)}>
        {c.head.slice(0, 12)} · 检查 {c.request_id.slice(0, 8)}
      </Button>)}
    </details>}
  </section>
}
