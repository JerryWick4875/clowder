import { Button as BaseButton } from '@base-ui/react/button'
import { Avatar as BaseAvatar } from '@base-ui/react/avatar'
import { Tooltip as Tip } from '@base-ui/react/tooltip'
import { LoaderCircle } from 'lucide-react'
import { useId, type ComponentProps, type ReactElement, type ReactNode } from 'react'
import s from './controls.module.css'

type ButtonProps = ComponentProps<'button'> & {
  variant?: 'primary' | 'secondary' | 'quiet' | 'danger'
  busy?: boolean
}

export function Button({
  variant = 'secondary',
  busy,
  disabled,
  children,
  className = '',
  ...props
}: ButtonProps) {
  return (
    <BaseButton
      type="button"
      {...props}
      data-variant={variant}
      aria-busy={busy}
      className={s.button + ' ' + className}
      disabled={disabled || busy}
    >
      {busy && <LoaderCircle aria-hidden className={s.spin} />}
      {children}
    </BaseButton>
  )
}

export function Tooltip({ label, children }: { label: string; children: ReactElement }) {
  const id = useId()
  return (
    <Tip.Provider delay={350}>
      <Tip.Root>
        <Tip.Trigger render={children} aria-describedby={id} />
        <Tip.Portal>
          <Tip.Positioner sideOffset={6} className={s.layer}>
            <Tip.Popup id={id} role="tooltip" className={s.tooltip}>
              {label}
            </Tip.Popup>
          </Tip.Positioner>
        </Tip.Portal>
      </Tip.Root>
    </Tip.Provider>
  )
}

export function IconButton({ label, children, ...props }: ButtonProps & { label: string }) {
  return (
    <Tooltip label={label}>
      <Button variant="quiet" data-icon-only="" {...props} aria-label={label}>
        {children}
      </Button>
    </Tooltip>
  )
}

export type Tone = 'neutral' | 'accent' | 'success' | 'warning' | 'danger'
export function Badge({ tone = 'neutral', children }: { tone?: Tone; children: ReactNode }) {
  return (
    <span className={s.badge} data-tone={tone}>
      {children}
    </span>
  )
}
export function Avatar({ name, children }: { name: string; children?: ReactNode }) {
  return (
    <BaseAvatar.Root className={s.avatar} role="img" aria-label={name}>
      <BaseAvatar.Fallback>{children ?? Array.from(name)[0]}</BaseAvatar.Fallback>
    </BaseAvatar.Root>
  )
}
