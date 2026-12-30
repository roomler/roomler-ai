// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * How the UI shows an id it has no name for: an ellipsis and the id's LAST 6
 * characters (`…a1b2c3`, the operator's decision of 2026-11-21, #4214).
 *
 * An ObjectId starts with its creation time in seconds and ends with a counter
 * that differs for every id one server mints. The first 6 characters read alike
 * for ids made within the same 256 seconds, and the first 8 within the same
 * second: two devices enrolled by one script could not be told apart.
 */
export function shortId(id: string | null | undefined): string {
  if (!id) return '—'
  return id.length > 8 ? `…${id.slice(-6)}` : id
}
