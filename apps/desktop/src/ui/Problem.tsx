import { WarningIcon } from '@phosphor-icons/react'

export function Problem({ text }: { text: string | null | undefined }) {
  if (!text) return null
  return (
    <p role="alert" className="caution">
      <WarningIcon aria-hidden />
      {text}
    </p>
  )
}
