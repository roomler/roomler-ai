// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #3740 — a picked folder's files go under the same paths as a dropped one's.
// #3739 — a batch of downloads counts each entry by its own outcome.
import { describe, expect, it } from 'vitest'
import {
  FOLDER_MAX_DEPTH,
  FOLDER_MAX_FILES,
  downloadsOutcomeMessage,
  pickedFolderEntries,
} from '@/composables/fileTransfers'

/** A file as `<input webkitdirectory>` lists it. */
function picked(path: string): File {
  const f = new File(['x'], path.split('/').pop()!)
  Object.defineProperty(f, 'webkitRelativePath', { value: path })
  return f
}
const paths = (list: string[]) => pickedFolderEntries(list.map(picked)).map((e) => e.relPath)

describe('#3740 — the files of a picked folder', () => {
  it('keep the folder’s name once, and their place in it', () => {
    expect(paths(['l2fold/l2-one.bin', 'l2fold/sub/l2-two.bin'])).toEqual([
      'l2fold/l2-one.bin',
      'l2fold/sub/l2-two.bin',
    ])
  })
  it('leave hidden files and folders behind, as a drop does', () => {
    expect(paths(['f/.env', 'f/.git/config', 'f/a.txt'])).toEqual(['f/a.txt'])
    expect(paths(['.ssh/config'])).toEqual([])
  })
  it('stop at the same limits as a drop', () => {
    const deep = (n: number) => `f/${'d/'.repeat(n - 1)}x`
    expect(paths([deep(FOLDER_MAX_DEPTH), deep(FOLDER_MAX_DEPTH + 1)])).toEqual([deep(FOLDER_MAX_DEPTH)])
    expect(paths(Array.from({ length: FOLDER_MAX_FILES + 1 }, (_, i) => `f/${i}`))).toHaveLength(FOLDER_MAX_FILES)
  })
})

describe('#3739 — what a batch of downloads says', () => {
  it.each([
    [['done', 'done'], 'success', 'Downloaded 2 entries'],
    [['done', 'failed', 'done'], 'error', 'Downloaded 2/3 — 1 failed'],
    [['failed', 'failed'], 'error', '2/2 downloads failed'],
    [['done', 'cancelled'], 'success', 'Downloaded 1/2; 1 cancelled'],
    [['failed', 'cancelled'], 'error', '1/2 downloads failed; 1 cancelled'],
    [['cancelled', 'cancelled'], 'info', '2 downloads cancelled'],
  ] as const)('%j', (outcomes, level, text) => {
    expect(downloadsOutcomeMessage([...outcomes])).toEqual({ level, text })
  })
})
