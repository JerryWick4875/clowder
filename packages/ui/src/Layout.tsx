import { ScrollArea as Area } from '@base-ui/react/scroll-area'
import { Separator as Rule } from '@base-ui/react/separator'
import { useId, useRef, useState, type ReactNode } from 'react'
import s from './controls.module.css'

export function Separator() {
  return <Rule className={s.separator} />
}
export function ScrollArea({
  label,
  children,
  maxHeight,
}: {
  label: string
  children: ReactNode
  maxHeight?: number
}) {
  return (
    <Area.Root className={s.area}>
      <Area.Viewport
        className={s.areaViewport}
        role="region"
        aria-label={label}
        style={{ maxHeight }}
      >
        <Area.Content>{children}</Area.Content>
      </Area.Viewport>
      <Area.Scrollbar className={s.scrollbar}>
        <Area.Thumb className={s.scrollThumb} />
      </Area.Scrollbar>
      <Area.Scrollbar className={s.scrollbar} orientation="horizontal">
        <Area.Thumb className={s.scrollThumb} />
      </Area.Scrollbar>
      <Area.Corner />
    </Area.Root>
  )
}

interface SplitProps {
  label: string
  first: ReactNode
  second: ReactNode
  vertical?: boolean
}
export function Resizable({ label, first, second, vertical = false }: SplitProps) {
  const container = useRef<HTMLDivElement>(null)
  const [ratio, setRatio] = useState(50)
  const origin = useRef<number | null>(null)
  const id = useId()
  const resize = (n: number) => setRatio(Math.max(20, Math.min(80, Math.round(n))))
  function cancel() {
    if (origin.current !== null) setRatio(origin.current)
    origin.current = null
  }
  const track = 'minmax(0,' + ratio + 'fr) 12px minmax(0,' + (100 - ratio) + 'fr)'
  return (
    <div
      ref={container}
      className={s.split}
      style={vertical ? { gridTemplateRows: track } : { gridTemplateColumns: track }}
    >
      <div id={id}>{first}</div>
      <div
        className={s.handle}
        role="separator"
        aria-label={label}
        aria-controls={id}
        aria-orientation={vertical ? 'horizontal' : 'vertical'}
        aria-valuemin={20}
        aria-valuemax={80}
        aria-valuenow={ratio}
        aria-valuetext={ratio + '%'}
        tabIndex={0}
        onDoubleClick={() => resize(50)}
        onPointerDown={(e) => {
          if (e.button !== 0 || !e.isPrimary) return
          origin.current = ratio
          e.currentTarget.focus()
          e.currentTarget.setPointerCapture(e.pointerId)
        }}
        onPointerMove={(e) => {
          if (origin.current === null || !container.current || !e.isPrimary) return
          const box = container.current.getBoundingClientRect()
          const size = vertical ? box.height : box.width
          if (size > 12)
            resize(
              (100 * ((vertical ? e.clientY - box.top : e.clientX - box.left) - 6)) / (size - 12),
            )
        }}
        onPointerUp={() => {
          origin.current = null
        }}
        onBlur={cancel}
        onLostPointerCapture={cancel}
        onPointerCancel={cancel}
        onKeyDown={(e) => {
          if (e.key === 'Escape') cancel()
          else if (e.key === (vertical ? 'ArrowDown' : 'ArrowRight')) resize(ratio + 5)
          else if (e.key === (vertical ? 'ArrowUp' : 'ArrowLeft')) resize(ratio - 5)
          else if (e.key === 'Home') resize(20)
          else if (e.key === 'End') resize(80)
          else return
          e.preventDefault()
        }}
      />
      <div>{second}</div>
    </div>
  )
}
