const units = ['byte', 'kilobyte', 'megabyte', 'gigabyte', 'terabyte'] as const

/** Decimal units, matching how iOS and drive makers state capacity. */
export function bytes(value: number, locale?: string): string {
  const step = value < 1 ? 0 : Math.min(units.length - 1, Math.floor(Math.log10(value) / 3))
  const amount = value / 1000 ** step
  return new Intl.NumberFormat(locale, {
    style: 'unit',
    unit: units[step] ?? 'byte',
    unitDisplay: step === 0 ? 'long' : 'short',
    maximumFractionDigits: step === 0 || amount >= 100 ? 0 : 1,
  }).format(amount)
}

export function count(value: number, locale?: string): string {
  return new Intl.NumberFormat(locale).format(value)
}

/** The months between two moments, as short as the language allows. */
export function span(from: number, to: number, locale?: string): string {
  return new Intl.DateTimeFormat(locale, { year: 'numeric', month: 'short' }).formatRange(from, to)
}

export function monthName(year: number, month: number, locale?: string): string {
  return new Intl.DateTimeFormat(locale, { year: 'numeric', month: 'long' }).format(
    new Date(year, month - 1),
  )
}

export function day(at: number, locale?: string): string {
  return new Intl.DateTimeFormat(locale, { dateStyle: 'medium' }).format(at)
}

export function time(at: number, locale?: string): string {
  return new Intl.DateTimeFormat(locale, { timeStyle: 'short' }).format(at)
}

export function moment(at: number, locale?: string): string {
  return new Intl.DateTimeFormat(locale, { dateStyle: 'medium', timeStyle: 'short' }).format(at)
}

export function percent(fraction: number, locale?: string): string {
  return new Intl.NumberFormat(locale, { style: 'percent' }).format(fraction)
}

const spans = [
  ['day', 86_400],
  ['hour', 3_600],
  ['minute', 60],
] as const

export function ago(then: number, now: number, locale?: string): string {
  const seconds = Math.min(0, Math.round((then - now) / 1000))
  const format = new Intl.RelativeTimeFormat(locale, { numeric: 'auto' })
  for (const [unit, size] of spans) {
    if (-seconds >= size) return format.format(Math.round(seconds / size), unit)
  }
  return format.format(0, 'minute')
}

export function duration(seconds: number, locale?: string): string {
  const [unit, size] = spans.find(([, s]) => seconds >= s) ?? (['second', 1] as const)
  return new Intl.NumberFormat(locale, { style: 'unit', unit, unitDisplay: 'long' }).format(
    Math.floor(seconds / size),
  )
}

/** Hides all but the last four characters, and short values entirely. */
export function mask(value: string): string {
  return value.length > 4 ? `••••${value.slice(-4)}` : '••••'
}
