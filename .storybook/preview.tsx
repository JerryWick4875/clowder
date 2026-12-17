import { useLayoutEffect, useState, type ReactNode } from 'react'
import type { Preview } from '@storybook/react-vite'
import { Button, Switch, useDocumentTheme } from '@clowder/ui'
import '@clowder/ui/theme.css'
import s from './preview.module.css'

function Frame({
  title,
  name,
  children,
  full,
}: {
  title: string
  name: string
  children: ReactNode
  full: boolean
}) {
  const [dark, setDark] = useState(false)
  const [pine, setPine] = useState(false)
  const [compact, setCompact] = useState(false)
  useDocumentTheme(dark ? 'dark' : 'light')
  useLayoutEffect(() => {
    const { dataset } = document.documentElement
    dataset.palette = pine ? 'pine' : 'blue'
    dataset.density = compact ? 'compact' : 'standard'
    return () => {
      delete dataset.palette
      delete dataset.density
    }
  }, [pine, compact])
  return (
    <div className={s.page}>
      <header className={s.header}>
        <div className={s.path}>
          <b>Clowder</b>
          <span>/</span>
          {title.split('/')[0]}
          <span>/</span>
          {name}
        </div>
        <div role="group" aria-label="视觉方案" className={s.palette}>
          <Button
            aria-pressed={!pine}
            variant={!pine ? 'primary' : 'quiet'}
            onClick={() => setPine(false)}
          >
            澄蓝
          </Button>
          <Button
            aria-pressed={pine}
            variant={pine ? 'primary' : 'quiet'}
            onClick={() => setPine(true)}
          >
            松墨
          </Button>
        </div>
        <Switch label="紧凑" checked={compact} onCheckedChange={setCompact} />
        <Switch label="深色" checked={dark} onCheckedChange={setDark} />
      </header>
      {full ? (
        children
      ) : (
        <main className={s.card}>
          <h1>{name}</h1>
          {children}
        </main>
      )}
    </div>
  )
}

export default {
  parameters: {
    layout: 'fullscreen',
    options: {
      storySort: {
        order: ['工作台', '视觉基础', '基础', '输入', '导航', '反馈', '数据', '布局', '基础控件'],
      },
    },
  },
  decorators: [
    (Story, ctx) =>
      ctx.parameters.standalone ? (
        <Story />
      ) : (
        <Frame title={ctx.title} name={ctx.name} full={!!ctx.parameters.workbench}>
          <Story />
        </Frame>
      ),
  ],
} satisfies Preview
