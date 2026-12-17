import { Field } from '@base-ui/react/field'
import { Input as BaseInput } from '@base-ui/react/input'
import { Slider as Range } from '@base-ui/react/slider'
import { Checkbox as Check } from '@base-ui/react/checkbox'
import { Switch as Toggle } from '@base-ui/react/switch'
import { Radio as Option } from '@base-ui/react/radio'
import { RadioGroup as Group } from '@base-ui/react/radio-group'
import { Check as Tick } from 'lucide-react'
import { Combobox as Combo } from '@base-ui/react/combobox'
import { useId, type ReactNode, type ComponentProps } from 'react'
import s from './controls.module.css'

type FieldProps = { label: string; error?: string }
function LabeledField({ label, error, children }: FieldProps & { children: ReactNode }) {
  return (
    <Field.Root className={s.field} invalid={!!error}>
      <Field.Label>{label}</Field.Label>
      {children}
      {error && (
        <Field.Error match={true} render={<small />} role="alert">
          {error}
        </Field.Error>
      )}
    </Field.Root>
  )
}
export function Input({ label, error, ...props }: FieldProps & ComponentProps<'input'>) {
  return (
    <LabeledField label={label} error={error}>
      <BaseInput {...props} className={s.input} />
    </LabeledField>
  )
}
export function Textarea({
  label,
  error,
  id,
  name,
  value,
  defaultValue,
  disabled,
  ...props
}: FieldProps & ComponentProps<'textarea'>) {
  return (
    <LabeledField label={label} error={error}>
      <Field.Control
        id={id}
        name={name}
        value={value}
        defaultValue={defaultValue}
        disabled={disabled}
        className={s.input}
        render={<textarea {...props} />}
      />
    </LabeledField>
  )
}

type ToggleProps = Pick<
  Check.Root.Props,
  | 'name'
  | 'value'
  | 'id'
  | 'checked'
  | 'defaultChecked'
  | 'disabled'
  | 'required'
  | 'readOnly'
  | 'form'
  | 'inputRef'
> & {
  label: string
  onCheckedChange?: (checked: boolean) => void
}
export function Checkbox({ label, onCheckedChange, ...props }: ToggleProps) {
  return (
    <label className={s.toggle}>
      <Check.Root
        className={s.check}
        {...props}
        onCheckedChange={(checked) => onCheckedChange?.(checked)}
      >
        <Check.Indicator>
          <Tick size={14} strokeWidth={3} />
        </Check.Indicator>
      </Check.Root>
      {label}
    </label>
  )
}
export function Switch({ label, onCheckedChange, ...props }: ToggleProps) {
  return (
    <label className={s.toggle}>
      <Toggle.Root
        className={s.switch}
        {...props}
        onCheckedChange={(checked) => onCheckedChange?.(checked)}
      >
        <Toggle.Thumb className={s.thumb} />
      </Toggle.Root>
      {label}
    </label>
  )
}
export function RadioGroup({
  label,
  children,
  onValueChange,
  ...props
}: {
  label: string
  children: ReactNode
  name?: string
  value?: string
  defaultValue?: string
  disabled?: boolean
  required?: boolean
  onValueChange?: (value: string) => void
}) {
  return (
    <Group<string>
      aria-label={label}
      className={s.radios}
      {...props}
      onValueChange={(value) => onValueChange?.(value)}
    >
      {children}
    </Group>
  )
}
export function Radio({
  label,
  value,
  disabled,
}: {
  label: string
  value: string
  disabled?: boolean
}) {
  return (
    <label className={s.toggle}>
      <Option.Root value={value} className={s.radio} disabled={disabled}>
        <Option.Indicator className={s.dot} />
      </Option.Root>
      {label}
    </label>
  )
}

type SliderProps = Pick<
  Range.Root.Props<number>,
  'name' | 'min' | 'max' | 'step' | 'value' | 'defaultValue' | 'disabled' | 'form'
> & {
  label: string
  onValueChange?: (value: number) => void
}
export function Slider({ label, onValueChange, ...props }: SliderProps) {
  return (
    <Range.Root<number>
      className={s.field}
      {...props}
      onValueChange={(value) => onValueChange?.(value)}
    >
      <Range.Label>{label}</Range.Label>
      <Range.Control className={s.slider}>
        <Range.Track className={s.track}>
          <Range.Indicator className={s.fill} />
          <Range.Thumb className={s.knob} />
        </Range.Track>
      </Range.Control>
    </Range.Root>
  )
}

export function Combobox({
  label,
  options,
  onChange,
  disabled,
}: {
  label: string
  options: string[]
  onChange: (value: string | null) => void
  disabled?: boolean
}) {
  const inputId = useId()
  return (
    <Combo.Root<string>
      items={options}
      onValueChange={(next) => onChange(next)}
      disabled={disabled}
    >
      <div className={s.field}>
        <label htmlFor={inputId}>{label}</label>
        <Combo.Input
          aria-label={label}
          id={inputId}
          placeholder="输入关键词筛选"
          className={s.input}
        />
      </div>
      <Combo.Portal>
        <Combo.Positioner sideOffset={6} className={s.layer}>
          <Combo.Popup className={s.combo}>
            <Combo.Empty>没有匹配项</Combo.Empty>
            <Combo.List>
              {(item: string) => (
                <Combo.Item className={s.item} key={item} value={item}>
                  {item}
                  <Combo.ItemIndicator>✓</Combo.ItemIndicator>
                </Combo.Item>
              )}
            </Combo.List>
          </Combo.Popup>
        </Combo.Positioner>
      </Combo.Portal>
    </Combo.Root>
  )
}
