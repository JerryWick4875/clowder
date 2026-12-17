import type { ReactNode } from 'react'
import s from './samples.module.css'

export function Sample({
  hint,
  children,
  stack = false,
}: {
  hint: string
  children: ReactNode
  stack?: boolean
}) {
  return (
    <>
      <p className={s.hint}>{hint}</p>
      <div className={stack ? s.stack : s.row}>{children}</div>
    </>
  )
}
