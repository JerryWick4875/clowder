import { ContextMenu as Context } from '@base-ui/react/context-menu'
import { Menu } from '@base-ui/react/menu'
import { Tabs as Tab } from '@base-ui/react/tabs'
import { ChevronRight } from 'lucide-react'
import type { ReactNode } from 'react'
import { Button } from './Controls'
import s from './controls.module.css'

interface Action {
  label: string
  run: () => void
  disabled?: boolean
}

export function DropdownMenu({
  label,
  trigger,
  actions,
  iconOnly,
}: {
  label: string
  trigger: ReactNode
  actions: Action[]
  iconOnly?: boolean
}) {
  return (
    <Menu.Root>
      <Menu.Trigger
        render={
          <Button variant="quiet" data-icon-only={iconOnly ? '' : undefined} aria-label={label} />
        }
      >
        {trigger}
      </Menu.Trigger>
      <Menu.Portal>
        <Menu.Positioner className={s.layer} sideOffset={5}>
          <Menu.Popup className={s.menu}>
            {actions.map((a) => (
              <Menu.Item className={s.item} key={a.label} disabled={a.disabled} onClick={a.run}>
                {a.label}
              </Menu.Item>
            ))}
          </Menu.Popup>
        </Menu.Positioner>
      </Menu.Portal>
    </Menu.Root>
  )
}

export function ContextMenu({ children, actions }: { children: ReactNode; actions: Action[] }) {
  return (
    <Context.Root>
      <Context.Trigger
        tabIndex={0}
        className={s.context}
        onKeyDown={(event) => {
          if (event.key !== 'ContextMenu' && !(event.shiftKey && event.key === 'F10')) return
          event.preventDefault()
          const target = event.currentTarget
          const rect = target.getBoundingClientRect()
          target.dispatchEvent(
            new MouseEvent('contextmenu', {
              bubbles: true,
              cancelable: true,
              clientX: rect.x,
              clientY: rect.bottom,
            }),
          )
        }}
      >
        {children}
      </Context.Trigger>
      <Context.Portal>
        <Context.Positioner className={s.layer}>
          <Context.Popup className={s.menu}>
            {actions.map((a) => (
              <Context.Item className={s.item} key={a.label} disabled={a.disabled} onClick={a.run}>
                {a.label}
              </Context.Item>
            ))}
          </Context.Popup>
        </Context.Positioner>
      </Context.Portal>
    </Context.Root>
  )
}

export function Breadcrumb({ items }: { items: { label: string; onClick?: () => void }[] }) {
  return (
    <nav className={s.crumbs} aria-label="路径">
      {items.map(({ label, onClick }, index) => (
        <span key={index}>
          {index > 0 && <ChevronRight />}
          {onClick ? (
            <button onClick={onClick} type="button">
              {label}
            </button>
          ) : (
            <span aria-current={index === items.length - 1 ? 'page' : undefined}>{label}</span>
          )}
        </span>
      ))}
    </nav>
  )
}

export function Tabs({
  label,
  items,
}: {
  label: string
  items: { label: string; content: ReactNode; disabled?: boolean }[]
}) {
  return (
    <Tab.Root defaultValue={items[0]?.label}>
      <Tab.List aria-label={label} className={s.tabs}>
        {items.map((item) => (
          <Tab.Tab key={item.label} value={item.label} disabled={item.disabled}>
            {item.label}
          </Tab.Tab>
        ))}
      </Tab.List>
      {items.map((item) => (
        <Tab.Panel key={item.label} className={s.tabPanel} value={item.label} keepMounted>
          {item.content}
        </Tab.Panel>
      ))}
    </Tab.Root>
  )
}
