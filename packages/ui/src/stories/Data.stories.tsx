import { useState } from 'react'
import { Accordion, Badge, Button, CodeBlock, Empty, Table, Tree } from '../index'
import { Sample } from './Sample'
export default { title: '数据' }
export const Records = () => (
  <Sample stack hint="列宽不足时表格独立滚动。">
    <Table
      label="运行环境"
      columns={['设备', '系统账号', '状态']}
      rows={[
        ['atlas-lab', 'ops', <Badge tone="success">在线</Badge>],
        ['office-pc', 'helper', <Badge>离线</Badge>],
      ]}
    />
  </Sample>
)
Records.storyName = '数据表 · Table'
export function Files() {
  const [path, set] = useState('docs/README.md')
  return (
    <Sample stack hint="展开文件夹并选择同名文件，核对完整路径。">
      <Tree
        nodes={[{ name: 'docs', children: [{ name: 'README.md' }] }, { name: 'README.md' }]}
        selected={path}
        onOpen={set}
      />
      <output>{path}</output>
    </Sample>
  )
}
Files.storyName = '文件树 · Tree'
export const Details = () => (
  <Sample stack hint="展开查看事件原文，状态来自示例事件。">
    <Accordion title="查看命令输出">
      <CodeBlock>active (running)</CodeBlock>
    </Accordion>
    <Accordion title="执行位置" defaultOpen>
      ops@atlas-lab
    </Accordion>
  </Sample>
)
Details.storyName = '折叠详情 · Accordion'
export function NoData() {
  const [empty, set] = useState(true)
  return (
    <Sample stack hint="给出下一步操作。">
      {empty ? (
        <Empty title="没有匹配的文件">
          <Button onClick={() => set(false)}>清除筛选</Button>
        </Empty>
      ) : (
        <Button onClick={() => set(true)}>重新筛选</Button>
      )}
    </Sample>
  )
}
NoData.storyName = '空状态 · Empty'
export const Code = () => (
  <Sample stack hint="保留源文本与缩进，长行在块内滚动。">
    <CodeBlock language="YAML">{'server:\n  host: localhost\n  port: 8080'}</CodeBlock>
  </Sample>
)
Code.storyName = '代码块 · CodeBlock'
