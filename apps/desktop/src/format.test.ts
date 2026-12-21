import { expect, test } from 'vitest'
import { ago, bytes, duration } from './format'

test('sizes use decimal units and handle the edges', () => {
  expect(bytes(0, 'en')).toBe('0 bytes')
  expect(bytes(999, 'en')).toBe('999 bytes')
  expect(bytes(256_000_000_000, 'en')).toBe('256 GB')
  expect(bytes(1_500_000, 'en')).toBe('1.5 MB')
})

test('times never point to the future when clocks disagree', () => {
  expect(ago(5_000, 0, 'en')).toBe('this minute')
  expect(ago(0, 7_200_000, 'en')).toBe('2 hours ago')
  expect(duration(3_700, 'en')).toBe('1 hour')
})
