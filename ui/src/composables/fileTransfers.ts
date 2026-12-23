// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * What the remote viewer's file transfers decide without a session: which files
 * of a picked folder go (#3740), whether a download has every byte, and what a
 * batch of downloads says at its end (#3739). Pure, so a spec drives them.
 */

/** A folder upload's limits, for a drop and for the picker alike. */
export const FOLDER_MAX_FILES = 5000
export const FOLDER_MAX_DEPTH = 32

export type FolderEntry = { file: File; relPath: string }

/** Whether this browser's file input can pick a folder. */
export function canPickFolder(): boolean {
  return typeof HTMLInputElement !== 'undefined' && 'webkitdirectory' in HTMLInputElement.prototype
}

/**
 * #3740 — the files of a folder chosen with `<input webkitdirectory>`, as a
 * drop of the same folder gives them (`walkFolderEntry`): each one's path
 * starts with the folder's own name, hidden files and folders stay out, and the
 * same limits hold. `note` is what the person must be told of it, or null: that
 * there is nothing to send, or that some files stay behind.
 */
export function pickedFolderEntries(files: Iterable<File>): { entries: FolderEntry[]; note: string | null } {
  const entries: FolderEntry[] = []
  let over = 0
  for (const file of files) {
    const relPath = file.webkitRelativePath || file.name
    const parts = relPath.split('/')
    if (parts.length - 1 > FOLDER_MAX_DEPTH || parts.some((p) => p.startsWith('.'))) continue
    if (entries.length < FOLDER_MAX_FILES) entries.push({ file, relPath })
    else over++
  }
  let note: string | null = null
  if (entries.length === 0) note = 'That folder has no files to send. Hidden files are left out.'
  else if (over > 0) note = `A folder upload takes ${FOLDER_MAX_FILES} files: the other ${over} are not sent.`
  return { entries, note }
}

/**
 * #3739 — why a download that reached its `files:eof` is not whole, or null.
 * `sent` is what the device says it sent; `offered` is the size it named first
 * (null for a folder's zip, whose size nobody knows ahead). A file still being
 * written on the device may give more than it offered: every byte sent arrived,
 * so that is whole.
 */
export function missingBytes(received: number, sent: number, offered: number | null): string | null {
  const whole = Math.max(sent, offered ?? 0)
  return received === sent && received >= whole
    ? null
    : `the file is incomplete: ${received} of ${whole} bytes arrived`
}

export type DownloadOutcome = 'done' | 'failed' | 'cancelled'

/** #3739 — what a batch of downloads says at its end, each entry by its own outcome. */
export function downloadsOutcomeMessage(outcomes: DownloadOutcome[]): {
  level: 'success' | 'error' | 'info'
  text: string
} {
  const count = (o: DownloadOutcome) => outcomes.filter((x) => x === o).length
  const [done, failed, cancelled] = [count('done'), count('failed'), count('cancelled')]
  const all = outcomes.length
  const andCancelled = cancelled > 0 ? `; ${cancelled} cancelled` : ''
  if (failed > 0) {
    return {
      level: 'error',
      text:
        (done === 0 ? `${failed}/${all} downloads failed` : `Downloaded ${done}/${all} — ${failed} failed`) +
        andCancelled,
    }
  }
  if (done === 0) return { level: 'info', text: `${cancelled} downloads cancelled` }
  return { level: 'success', text: (cancelled > 0 ? `Downloaded ${done}/${all}` : `Downloaded ${done} entries`) + andCancelled }
}
