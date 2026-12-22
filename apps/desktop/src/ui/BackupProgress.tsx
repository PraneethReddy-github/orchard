import type { BackupTask } from '../bindings/BackupTask'
import { bytes } from '../format'
import { t } from '../messages'
import { useRequests } from './useRequests'

export function BackupProgress({ task }: { task: BackupTask }) {
  const { busy, send } = useRequests()
  const { work, step, percent } = task
  const text = t(work === 'make' ? `backups.step.${step}` : `backups.work.${work}`)
  return (
    <div className="work">
      <span role="status">{text}</span>
      <progress aria-label={text} max={100} value={percent ?? undefined} />
      <span className="quiet">{task.bytes > 0 && bytes(task.bytes)}</span>
      {(work === 'make' || work === 'check' || work === 'extract') && (
        <button disabled={busy} onClick={() => void send({ method: 'stop_backup' })}>
          {t('backups.stop')}
        </button>
      )}
    </div>
  )
}
