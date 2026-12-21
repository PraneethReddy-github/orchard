import { expect, test } from 'vitest'
import { arrange, topOf, visible } from './gallery'

const section = (count: number) => ({ year: 2026, month: 1, count })

test('months stack below each other and only whole rows count', () => {
  const blocks = arrange([section(5), section(1), section(8)], 4, 100, 50)
  expect(blocks.map((b) => [b.first, b.top, b.height])).toEqual([
    [0, 0, 250],
    [5, 250, 150],
    [6, 400, 250],
  ])
  expect([0, 4, 5, 13].map((i) => topOf(blocks, i, 4, 100, 50))).toEqual([50, 150, 300, 550])
})

test('only the rows between two heights are drawn', () => {
  const [block] = arrange([section(1000)], 4, 100, 50)
  if (!block) throw new Error('no block')
  expect(visible(block, -500, 10, 4, 100, 50)).toEqual([0, 0])
  expect(visible(block, 0, 149, 4, 100, 50)).toEqual([0, 4])
  expect(visible(block, 1050, 1149, 4, 100, 50)).toEqual([40, 44])
  // Never beyond the last item.
  expect(visible(block, 24_900, 99_000, 4, 100, 50)).toEqual([992, 1000])
})
