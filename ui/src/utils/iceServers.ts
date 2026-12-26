// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD

/** #5275 — the form of an ICE address: its scheme, and the transport it names.
 *  For the console and the connect record, so neither its host nor anything
 *  else of it. */
export function iceAddressForm(url: string): string {
  const m = /^(stuns?|turns?):[^?]*(\?.*)?$/i.exec(url)
  if (!m) return 'other'
  const scheme = m[1].toLowerCase()
  if (m[2] === undefined) return scheme
  const transport = /^\?transport=(udp|tcp)$/i.exec(m[2])
  return `${scheme}?${transport ? `transport=${transport[1].toLowerCase()}` : 'other'}`
}

/** Does this browser take a peer with this ICE server? A peer nobody has
 *  started gathers nothing, and it is closed at once. */
function takes(server: RTCIceServer): boolean {
  try {
    new RTCPeerConnection({ iceServers: [server] }).close()
    return true
  } catch {
    return false
  }
}

/** #5275 — hand `servers` to the browser through `use`. A browser refuses the
 *  WHOLE list over one address it does not like, by throwing. Then the
 *  addresses are tried one by one, `refused` hears the forms of those left
 *  out, and `use` runs once more with the others. A browser that takes the
 *  list costs nothing more, and one that throws for another reason throws. */
export function withUsableIceServers<T>(
  servers: RTCIceServer[] | undefined,
  use: (servers: RTCIceServer[] | undefined) => T,
  refused: (forms: string[], error: unknown) => void,
): T {
  try {
    return use(servers)
  } catch (error) {
    const forms = new Set<string>()
    const usable = (servers ?? []).flatMap((server) => {
      const urls = [server.urls].flat().filter((url) => {
        const ok = takes({ ...server, urls: [url] })
        if (!ok) forms.add(iceAddressForm(url))
        return ok
      })
      return urls.length > 0 ? [{ ...server, urls }] : []
    })
    if (forms.size === 0) throw error
    refused([...forms], error)
    return use(usable)
  }
}
