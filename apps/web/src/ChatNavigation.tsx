import { Button } from '@clowder/ui'
import { Bot, ChevronLeft, MessagesSquare } from 'lucide-react'
import {
  cloneElement,
  type ReactElement,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
} from 'react'
import { createPortal } from 'react-dom'
import type { BotSessionPickerProps } from './BotSessionPicker'
import type { BotChatSelection } from './Chat'
import styles from './App.module.css'

export type BotPanel = ReactElement<BotSessionPickerProps>

type Panel = 'sessions' | 'bots'

export function useNarrowLayout() {
  const [media] = useState(() => window.matchMedia?.('(max-width: 52rem)'))
  const [narrow, setNarrow] = useState(media?.matches ?? false)
  useEffect(() => {
    if (!media) return
    const resize = () => setNarrow(media.matches)
    media.addEventListener('change', resize)
    return () => media.removeEventListener('change', resize)
  }, [media])
  return narrow
}

export function useChatNavigation(viewport: RefObject<HTMLDivElement | null>) {
  const narrow = useNarrowLayout()
  const [panel, setPanel] = useState<Panel | null>(null)
  const scroll = useRef(0)
  const trigger = useRef<HTMLButtonElement | null>(null)
  useLayoutEffect(() => {
    if (!panel) {
      trigger.current?.focus({ preventScroll: true })
      trigger.current = null
    }
  }, [panel])

  function open(next: Panel, button: HTMLButtonElement) {
    trigger.current = button
    scroll.current = viewport.current?.scrollTop ?? 0
    setPanel(next)
  }
  function cancel() {
    if (viewport.current) viewport.current.scrollTop = scroll.current
    close()
  }
  function close() {
    setPanel(null)
  }

  useLayoutEffect(close, [narrow])

  function navigation(list: ReactNode, hasBots: boolean, jump: ReactNode) {
    if (!narrow) return list
    return (
      <nav className={styles.mobileNav} aria-label="对话导航">
        <Button aria-haspopup="dialog" onClick={(e) => open('sessions', e.currentTarget)}>
          <MessagesSquare aria-hidden />
          会话
        </Button>
        {hasBots && (
          <Button aria-haspopup="dialog" onClick={(e) => open('bots', e.currentTarget)}>
            <Bot aria-hidden />
            Bot
          </Button>
        )}
        {jump}
        {panel === 'sessions' && (
          <NavigationDialog title="切换会话" close={cancel}>
            {list}
          </NavigationDialog>
        )}
      </nav>
    )
  }

  return { narrow, navigation, picking: panel === 'bots', close, cancel, open }
}

function NavigationDialog({
  title,
  close,
  children,
  action,
}: {
  title: string
  close: () => void
  children: ReactNode
  action?: ReactNode
}) {
  const dialog = useRef<HTMLDialogElement>(null)
  useLayoutEffect(() => {
    const element = dialog.current!
    element.showModal()
    return () => element.close()
  }, [])
  return (
    <dialog ref={dialog} className={styles.navigationDialog} aria-label={title} onCancel={close}>
      <div className={styles.statusRow}>
        <Button variant="quiet" onClick={close}>
          <ChevronLeft aria-hidden />
          返回对话
        </Button>
        {action}
      </div>
      {children}
    </dialog>
  )
}

// A stable portal keeps the picker's radio groups and loaded snapshots intact
// when the user moves it from the dialog into the new-session composer.
function PickerSlot({
  children,
  close,
  action,
  hidden,
}: {
  children: ReactNode
  close?: () => void
  action?: ReactNode
  hidden?: boolean
}) {
  const [host] = useState(() => document.createElement('div'))
  const slot = (
    <div
      hidden={hidden}
      ref={(node) => {
        if (node && host.parentNode !== node) node.append(host)
      }}
    />
  )
  return (
    <>
      {close ? (
        <NavigationDialog title="选择 Bot" close={close} action={action}>
          {slot}
        </NavigationDialog>
      ) : (
        slot
      )}
      {createPortal(children, host)}
    </>
  )
}

export function BotSetup({
  panel,
  active,
  hidden,
  picking,
  close,
  cancel,
  confirm,
}: {
  panel?: BotPanel
  active: boolean
  hidden: boolean
  picking: boolean
  close: () => void
  cancel: () => void
  confirm: (selection: BotChatSelection) => void
}) {
  // The preview gets the next key. Only confirmation replaces the original
  // picker, so cancelling never changes a previously confirmed choice.
  const [generation, setGeneration] = useState(0)
  const [choice, setChoice] = useState<BotChatSelection | null>(null)
  useEffect(() => {
    if (!picking) setChoice(null)
  }, [picking])
  function enter() {
    if (!choice) return
    confirm(choice)
    setGeneration(generation + 1)
    close()
  }

  return (
    <>
      {active && panel && (
        <PickerSlot key={generation} hidden={hidden}>
          {panel}
        </PickerSlot>
      )}
      {picking && panel && (
        <PickerSlot
          key={generation + 1}
          close={cancel}
          action={
            <Button variant="primary" disabled={!choice} onClick={enter}>
              进入对话
            </Button>
          }
        >
          {cloneElement(panel, { onSelectionChange: setChoice, onExit: undefined })}
        </PickerSlot>
      )}
    </>
  )
}
