import { Accordion as Disclosure } from '@base-ui/react/accordion'
import { ChevronDown, ChevronRight, FileText, Folder, Inbox } from 'lucide-react'
import { useState, type ReactNode } from 'react'
import s from './controls.module.css'

export interface TreeNode {
  name: string
  children?: TreeNode[]
}
interface TreeProps {
  nodes: TreeNode[]
  selected?: string
  onOpen: (path: string) => void
}

function Branch({
  node,
  path,
  selected,
  onOpen,
}: Omit<TreeProps, 'nodes'> & { node: TreeNode; path: string }) {
  const [expanded, setExpanded] = useState(true)
  const Icon = expanded ? ChevronDown : ChevronRight
  return (
    <li>
      {node.children ? (
        <>
          <button type="button" aria-expanded={expanded} onClick={() => setExpanded(!expanded)}>
            <Icon />
            <Folder />
            {node.name}
          </button>
          {expanded && (
            <ul>
              {node.children.map((child) => (
                <Branch
                  key={child.name}
                  node={child}
                  path={path + '/' + child.name}
                  selected={selected}
                  onOpen={onOpen}
                />
              ))}
            </ul>
          )}
        </>
      ) : (
        <button
          type="button"
          aria-current={path === selected ? 'true' : undefined}
          onClick={() => onOpen(path)}
        >
          <FileText />
          {node.name}
        </button>
      )}
    </li>
  )
}
export function Tree({ nodes, selected, onOpen }: TreeProps) {
  return (
    <ul className={s.tree}>
      {nodes.map((node) => (
        <Branch key={node.name} node={node} path={node.name} selected={selected} onOpen={onOpen} />
      ))}
    </ul>
  )
}

export function Table({
  label,
  columns,
  rows,
}: {
  label: string
  columns: string[]
  rows: ReactNode[][]
}) {
  return (
    <div className={s.scroll}>
      <table aria-label={label} className={s.table}>
        <thead>
          <tr>
            {columns.map((column) => (
              <th scope="col" key={column}>
                {column}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row, index) => (
            <tr key={index}>
              {row.map((cell, i) => (
                <td key={i}>{cell}</td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  )
}
export function Accordion({
  title,
  children,
  defaultOpen = false,
}: {
  title: ReactNode
  children: ReactNode
  defaultOpen?: boolean
}) {
  return (
    <Disclosure.Root className={s.accordion} defaultValue={defaultOpen ? ['section'] : []}>
      <Disclosure.Item value="section">
        <Disclosure.Header>
          <Disclosure.Trigger className={s.disclose}>
            <ChevronRight size={14} />
            {title}
          </Disclosure.Trigger>
        </Disclosure.Header>
        <Disclosure.Panel>{children}</Disclosure.Panel>
      </Disclosure.Item>
    </Disclosure.Root>
  )
}
export function Empty({ title, children }: { title: string; children?: ReactNode }) {
  return (
    <div className={s.empty}>
      <Inbox />
      <strong>{title}</strong>
      {children}
    </div>
  )
}
export function CodeBlock({ children, language }: { children: string; language?: string }) {
  return (
    <pre className={s.code} aria-label={language}>
      <code>{children}</code>
    </pre>
  )
}
