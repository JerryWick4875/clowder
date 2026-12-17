import { Progress as Bar } from '@base-ui/react/progress'
import { Toast as Notice } from '@base-ui/react/toast'
import { AlertDialog as Alert } from '@base-ui/react/alert-dialog'
import { Dialog as Modal } from '@base-ui/react/dialog'
import { Popover as Pop } from '@base-ui/react/popover'
import { X } from 'lucide-react'
import { useEffect, useId, useRef, type ReactNode } from 'react'
import { Button } from './Controls'
import s from './controls.module.css'

interface Prompt {
  trigger: ReactNode
  title: string
  description: string
}
export function AlertDialog({
  trigger,
  title,
  description,
  confirm,
  onConfirm,
}: Prompt & { confirm: string; onConfirm: () => void }) {
  const cancel = useRef<HTMLButtonElement>(null)
  return (
    <Alert.Root>
      <Alert.Trigger render={<Button />}>{trigger}</Alert.Trigger>
      <Alert.Portal>
        <Alert.Backdrop className={s.backdrop} />
        <Alert.Popup className={s.modal} initialFocus={cancel}>
          <Alert.Title>{title}</Alert.Title>
          <Alert.Description>{description}</Alert.Description>
          <div className={s.actions}>
            <Alert.Close ref={cancel} render={<Button />}>
              取消
            </Alert.Close>
            <Alert.Close onClick={onConfirm} render={<Button variant="danger" />}>
              {confirm}
            </Alert.Close>
          </div>
        </Alert.Popup>
      </Alert.Portal>
    </Alert.Root>
  )
}

export function Dialog({
  trigger,
  title,
  description,
  children,
}: Prompt & { children: ReactNode }) {
  return (
    <Modal.Root>
      <Modal.Trigger render={<Button />}>{trigger}</Modal.Trigger>
      <Modal.Portal>
        <Modal.Backdrop className={s.backdrop} />
        <Modal.Popup className={s.modal}>
          <Modal.Title>{title}</Modal.Title>
          <Modal.Description>{description}</Modal.Description>
          {children}
          <div className={s.actions}>
            <Modal.Close render={<Button />}>关闭</Modal.Close>
          </div>
        </Modal.Popup>
      </Modal.Portal>
    </Modal.Root>
  )
}

export function Popover({
  trigger,
  title,
  children,
}: {
  trigger: ReactNode
  title: string
  children: ReactNode
}) {
  return (
    <Pop.Root>
      <Pop.Trigger render={<Button />}>{trigger}</Pop.Trigger>
      <Pop.Portal>
        <Pop.Positioner className={s.layer} sideOffset={6}>
          <Pop.Popup className={s.pop}>
            <Pop.Title>{title}</Pop.Title>
            {children}
          </Pop.Popup>
        </Pop.Positioner>
      </Pop.Portal>
    </Pop.Root>
  )
}

interface ToastProps {
  children: ReactNode
  onClose: () => void
}

function ActiveToast({ children, onClose }: ToastProps) {
  const { toasts, add } = Notice.useToastManager()
  const id = useId()
  const origin = useRef<HTMLElement | null>(null)
  useEffect(() => {
    add({
      id,
      title: children,
      timeout: 0,
      onClose() {
        origin.current?.focus()
        onClose()
      },
    })
  }, [id, add, children, onClose])
  return (
    <Notice.Portal>
      <Notice.Viewport
        aria-label="通知"
        className={s.viewport}
        onFocusCapture={({ currentTarget, relatedTarget }) => {
          if (relatedTarget instanceof HTMLElement && !currentTarget.contains(relatedTarget)) {
            origin.current = relatedTarget
          }
        }}
        onBlurCapture={({ currentTarget, relatedTarget }) => {
          if (!currentTarget.contains(relatedTarget)) origin.current = null
        }}
      >
        {toasts.map((toast) => (
          <Notice.Root key={toast.id} className={s.toast} toast={toast}>
            <Notice.Title />
            <Notice.Close
              aria-hidden={false}
              aria-label="关闭通知"
              render={<Button variant="quiet" data-icon-only="" />}
            >
              <X />
            </Notice.Close>
          </Notice.Root>
        ))}
      </Notice.Viewport>
    </Notice.Portal>
  )
}

export function Toast(props: ToastProps) {
  return (
    <Notice.Provider>
      <ActiveToast {...props} />
    </Notice.Provider>
  )
}

export function Progress({ label, value }: { label: string; value?: number }) {
  return (
    <Bar.Root className={s.field} value={value ?? null}>
      <div className={s.progressLabel}>
        <Bar.Label>{label}</Bar.Label>
        {value !== undefined && <Bar.Value />}
      </div>
      <Bar.Track className={s.track}>
        <Bar.Indicator className={s.fill} />
      </Bar.Track>
    </Bar.Root>
  )
}

export function Skeleton({ lines = 3 }: { lines?: number }) {
  return (
    <div role="status" aria-label="正在加载" className={s.skeleton}>
      {Array.from({ length: lines }, (_, index) => (
        <span key={index} />
      ))}
    </div>
  )
}
