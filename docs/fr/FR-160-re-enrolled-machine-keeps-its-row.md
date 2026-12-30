# FR-160: A machine that enrolls again keeps its device row, even when its machine id changed

**CLOSED 2026-12-23, not planned** (#4528), by the operator's ruling of 2026-12-23. It was met once, on one Mac, and nothing was built. A machine
whose id changed still gets a second device row when it enrolls again, and an admin removes the old one by hand. Reopen it on a
second case. A build would then prove the old row by the device's own key, never by a similar name.

**Anchors:** master `99b06ced17` (closed 2026-12-23): this spec is the record of the question. It was written at the close from
[#4528](https://github.com/roomler/roomler-ai/issues/4528), whose evidence was read at master `e488aef77`.

## Goal

A machine that enrolls again lands on its own device row: the same row, with the name the operator gave it, its tags, its
overlay address and its MagicDNS name. This holds when the machine id it sends has changed since its first enrollment.

## Evidence (master `e488aef77`)

- Device rows are unique on the organization and the machine id, so a known machine reuses its row only while it sends the
  same id.
- The daemon's id was a hash of the host name, the OS, the architecture and the config path. FR-129 B2 (#3077) moved the
  root half on macOS to the hardware's UUID. Nothing carries an existing row across such a change.
- One Mac, enrolled under the old id, ran the setup wizard again after B2 and got a second row with no display name, no
  tags, a new overlay address and a `-2` MagicDNS name. For 17 days a lookup by the display name reached the old row.

## Acceptance criteria

None is met: nothing was built.

- [ ] A Mac enrolled under the old id, then updated and enrolled again through the wizard, keeps its row, with no second one.
- [ ] The same on Linux and on Windows, after a host rename and after a config path move.
- [ ] A lookup by name that matches two rows refuses and names both; one that matches a long-offline row names the online row
      of the same machine.
- [ ] The server counts today's pairs, and the count is read before and after.
- [ ] Docs: the device lifecycle, with a `docs/README.md` row.

## Related

FR-129 (#3022) · FR-159 (#4511), the tunnel client's identity · FR-141 (#3679) · FR-153 (#4337)
