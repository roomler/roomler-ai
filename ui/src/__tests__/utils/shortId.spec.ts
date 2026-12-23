// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #4214 — the short form of an id tells apart ids minted together, and it has
// one home: a copy of its own in a component is how three forms came to be.
import { readFileSync, readdirSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import { shortId } from '@/utils/shortId'

describe('shortId', () => {
  it('two ids minted in the same second read differently', () => {
    const [a, b] = ['6a70a3f10c2d4e5f6a7b8c01', '6a70a3f10c2d4e5f6a7b8c02']
    expect(shortId(a)).toBe('…7b8c01')
    expect(shortId(b)).toBe('…7b8c02')
  })

  it('keeps a short id whole, and says so when there is none', () => {
    expect(shortId('a1b2c3d4')).toBe('a1b2c3d4')
    expect(shortId('')).toBe('—')
    expect(shortId(undefined)).toBe('—')
  })

  it('no component or view cuts an id by itself', () => {
    const src = resolve(__dirname, '../..')
    const own = ['components', 'views'].flatMap((dir) =>
      readdirSync(join(src, dir), { recursive: true, encoding: 'utf8' })
        .filter((f) => f.endsWith('.vue'))
        .flatMap((f) =>
          readFileSync(join(src, dir, f), 'utf8')
            .split('\n')
            .filter((line) => /\b(id|current|\w*(_id|Id))\??\.slice\((0, ?[68]|-6)\)/.test(line))
            .map((line) => `${dir}/${f.replaceAll('\\', '/')}: ${line.trim()}`),
        ),
    )
    expect(own).toEqual([])
  })
})
