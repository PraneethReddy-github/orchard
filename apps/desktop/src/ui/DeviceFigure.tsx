import type { Icon } from '@phosphor-icons/react'

/** The device itself as the storage chart: its screen fills up as the storage does.
    Without a reading it stays an outline, so it cannot be mistaken for an empty device. */
export function DeviceFigure(props: { tablet: boolean; used?: number | undefined; icon: Icon }) {
  const [width, height, radius] = props.tablet ? [210, 280, 18] : [140, 292, 26]
  const bezel = 7
  const inner = height - bezel * 2
  const level = inner * (props.used ?? 0)
  const StateIcon = props.icon
  return (
    <svg
      className={props.used === undefined ? 'figure unknown' : 'figure'}
      viewBox={`0 0 ${String(width)} ${String(height)}`}
      aria-hidden
    >
      <defs>
        <clipPath id="screen">
          <rect x={bezel} y={bezel} width={width - bezel * 2} height={inner} rx={radius - bezel} />
        </clipPath>
      </defs>
      <rect className="figure-body" width={width} height={height} rx={radius} />
      <g clipPath="url(#screen)">
        <rect className="figure-screen" width={width} height={height} />
        {props.used !== undefined && (
          <rect
            className="figure-level"
            y={height - bezel - level}
            width={width}
            height={level + bezel}
          />
        )}
      </g>
      {props.used === undefined && (
        <StateIcon x={width / 2 - 24} y={height / 2 - 24} width={48} height={48} />
      )}
    </svg>
  )
}
