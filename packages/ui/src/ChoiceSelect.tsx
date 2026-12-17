import controls from './controls.module.css'
import { Select } from '@base-ui/react/select'
import { useId } from 'react'
import styles from './ChoiceSelect.module.css'

export interface Choice {
  value: string
  label: string
  detail?: string
  disabledReason?: string
}

interface Props {
  label: string
  options: Choice[]
  value: string | null
  onChange: (value: string) => void
}

function Summary({ option }: { option: Choice }) {
  return (
    <span className={styles.summary}>
      <span>{option.label}</span>
      {option.detail && <small>{option.detail}</small>}
      {option.disabledReason && <small>{option.disabledReason}</small>}
    </span>
  )
}

export function ChoiceSelect({ label, options, value, onChange }: Props) {
  const labelId = useId()
  const selected = options.find((item) => item.value === value)
  return (
    <div className={styles.field}>
      <span id={labelId}>{label}</span>
      <Select.Root
        items={options}
        value={selected?.value ?? null}
        onValueChange={(next) => {
          if (next !== null) onChange(next)
        }}
        disabled={!options.length}
      >
        <Select.Trigger aria-labelledby={labelId} className={styles.trigger}>
          <Select.Value>
            {() =>
              selected ? <Summary option={selected} /> : options.length ? '请选择' : '暂无选项'
            }
          </Select.Value>
          <Select.Icon>
            <svg
              width="18"
              height="18"
              viewBox="0 0 18 18"
              fill="none"
              stroke="currentColor"
              aria-hidden="true"
            >
              <path d="m5 7 4-4 4 4M5 11l4 4 4-4" strokeWidth="1.5" />
            </svg>
          </Select.Icon>
        </Select.Trigger>
        <Select.Portal>
          <Select.Positioner className={controls.layer} alignItemWithTrigger={false} sideOffset={6}>
            <Select.Popup className={styles.menu}>
              {options.map((option) => (
                <Select.Item
                  key={option.value}
                  value={option.value}
                  disabled={Boolean(option.disabledReason)}
                  className={styles.option}
                >
                  <Select.ItemText>
                    <Summary option={option} />
                  </Select.ItemText>
                  <Select.ItemIndicator>✓</Select.ItemIndicator>
                </Select.Item>
              ))}
            </Select.Popup>
          </Select.Positioner>
        </Select.Portal>
      </Select.Root>
    </div>
  )
}
