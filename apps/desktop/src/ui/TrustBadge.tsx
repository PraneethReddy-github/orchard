import {
  CheckCircleIcon,
  CircleDashedIcon,
  HandTapIcon,
  LockSimpleIcon,
  ProhibitIcon,
  QuestionIcon,
  WarningCircleIcon,
} from '@phosphor-icons/react'
import type { Trust } from '../bindings/Trust'
import { t } from '../messages'

export const trustIcons = {
  checking: CircleDashedIcon,
  untrusted: QuestionIcon,
  pending: HandTapIcon,
  denied: ProhibitIcon,
  locked: LockSimpleIcon,
  trusted: CheckCircleIcon,
  unreachable: WarningCircleIcon,
} as const

const tones = {
  checking: 'quiet',
  untrusted: 'warn',
  pending: 'warn',
  denied: 'bad',
  locked: 'warn',
  trusted: 'good',
  unreachable: 'bad',
} as const

export function TrustBadge({ trust }: { trust: Trust }) {
  const Icon = trustIcons[trust]
  return (
    <span className={`badge ${tones[trust]}`}>
      <Icon aria-hidden weight="bold" />
      {t(`trust.${trust}`)}
    </span>
  )
}
