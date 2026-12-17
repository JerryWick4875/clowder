import { CodeBlock, DropdownMenu, Empty, Resizable, Tree } from '@clowder/ui'
import { FileText, FolderOpen, MoreHorizontal } from 'lucide-react'
import { useState } from 'react'
import type { Scenario } from './scenarios'
import s from './workbench.module.css'

export function Files({ scenario, close }: { scenario: Scenario; close: () => void }) {
  const [vertical, setVertical] = useState(true)
  const [file, setFile] = useState(scenario.file)
  const files = Object.keys(scenario.files)
  return (
    <aside className={s.files} aria-label="文件面板">
      <header className={s.bar}>
        <div className={s.line}>
          <FolderOpen size={16} />
          <strong>文件</strong>
        </div>
        <DropdownMenu
          iconOnly
          label="文件面板操作"
          trigger={<MoreHorizontal />}
          actions={[
            { label: vertical ? '左右拆分' : '上下拆分', run: () => setVertical(!vertical) },
            { label: '关闭区域', run: close },
          ]}
        />
      </header>
      {files.length ? (
        <Resizable
          label="文件树占比"
          vertical={vertical}
          first={
            <div className={s.tree}>
              <Tree
                nodes={[{ name: 'workspace', children: files.map((name) => ({ name })) }]}
                selected={'workspace/' + file}
                onOpen={(path) => setFile(path.slice('workspace/'.length))}
              />
            </div>
          }
          second={
            <div className={s.preview}>
              <div className={s.line}>
                <FileText size={15} />
                {file}
              </div>
              <CodeBlock language={file}>{scenario.files[file] ?? ''}</CodeBlock>
            </div>
          }
        />
      ) : (
        <Empty title="暂无文件" />
      )}
    </aside>
  )
}
