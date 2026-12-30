<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- Copyright (C) 2026 G ROX EOOD -->
<template>
  <v-dialog v-model="open" max-width="760" scrollable :fullscreen="fullscreen">
    <v-card>
      <v-card-title class="d-flex align-center">
        <v-icon icon="mdi-cog-transfer-outline" color="primary" class="mr-2" />
        <!-- The span shrinks with an ellipsis (min-width: 0), so the title's own
             buttons stay on screen: a title never wraps, and a long device name
             used to push Close or Refresh past the edge on a phone. -->
        <span class="text-truncate" style="min-width: 0">Device configuration — {{ deviceLabel(agent) }}</span>
      </v-card-title>

      <v-card-text>
        <!-- Lead with what this screen IS. Every other dialog here writes a
             server-side policy that takes effect the moment it saves; this one
             writes a REQUEST that a device may decline, and a reader who
             assumes otherwise will misread everything below it. -->
        <v-alert
          type="info"
          variant="tonal"
          density="compact"
          class="mb-4"
          icon="mdi-transfer-right"
        >
          This records what you want the device to run. A connected device
          hears within seconds and an offline one the next time it connects —
          and it may refuse: these switches belong to whoever holds the machine,
          and a device only accepts them after someone enables
          <code>remote_config_enabled</code> on it directly.
        </v-alert>

        <!-- Where the last request actually got to. This is the whole reason
             the device reports back; without it, "saved" is all we could
             honestly say, and "saved" is not the question anyone is asking. -->
        <v-alert
          v-if="status"
          :type="status.type"
          variant="tonal"
          density="compact"
          class="mb-4"
          :icon="status.icon"
        >
          <div class="font-weight-medium">{{ status.title }}</div>
          <div class="text-body-2 mt-1">{{ status.detail }}</div>
          <div v-if="reportedKeys.live.length" class="text-body-2 mt-2">
            In force now: <strong>{{ reportedKeys.live.join(', ') }}</strong>
          </div>
          <div v-if="reportedKeys.needsRestart.length" class="text-body-2 mt-1">
            Saved on the device, waiting for a restart:
            <strong>{{ reportedKeys.needsRestart.join(', ') }}</strong>
          </div>
          <div v-if="reportedKeys.held.length" class="text-body-2 mt-1">
            Held by the device's crash guard:
            <strong>{{ reportedKeys.held.join(', ') }}</strong>
          </div>
          <div v-if="ignoresCanary" class="text-body-2 mt-1">
            This device's roomlerd predates <code>rc_media_canary</code> and
            ignores the list either way: it turns no path on and none off. To
            send a path back to its old code there, use
            <code>rc_media_legacy</code>.
          </div>
          <div v-if="report?.detail" class="text-body-2 mt-2 font-italic">
            {{ report.detail }}
          </div>
        </v-alert>

        <!-- ── Remote execution ──────────────────────────────────────────── -->
        <div class="text-subtitle-2 mb-1">Remote execution</div>
        <ManagedSwitch
          v-model="draft.exec_enabled"
          :disabled="!mayGrantExec"
          label="Accept remote commands (exec_enabled)"
        />
        <div class="text-caption text-medium-emphasis mb-1 ml-1">
          Commands run as <strong>root</strong> under systemd; on Windows as
          <strong>SYSTEM</strong> once the device is anchored, otherwise as the
          <strong>signed-in user</strong> (an attended install) or <strong>SYSTEM</strong>
          (SystemContext mode). Takes effect immediately on the device; no restart.
        </div>
        <div v-if="!mayGrantExec" class="text-caption text-error mb-4 ml-1">
          You need the <strong>EXEC_DEVICE</strong> permission to change this.
          Opening a door you cannot walk through is the same escalation as
          granting yourself the key.
        </div>
        <div v-else class="mb-4" />

        <!-- ── SSH ───────────────────────────────────────────────────────── -->
        <div class="text-subtitle-2 mb-1">SSH</div>
        <ManagedSwitch
          v-model="draft.ssh_enabled"
          :disabled="!mayGrantSsh"
          label="Run the SSH server (ssh_enabled)"
        />

        <v-expand-transition>
          <div v-if="sshDetailsShown">
            <v-textarea
              v-model="authorizedKeysText"
              :disabled="!mayGrantSsh"
              label="Authorized keys — one OpenSSH public key per line"
              placeholder="ssh-ed25519 AAAAC3Nza… you@laptop"
              rows="3"
              density="compact"
              variant="outlined"
              class="mt-3"
              hide-details
              persistent-placeholder
            />
            <div class="text-caption text-medium-emphasis mb-3 ml-1">
              Leave the box untouched to keep whatever the device already has.
              These keys are the break-glass route, for when the server cannot
              be reached: an empty list removes the device’s own, and then only
              server grants (<code>roomler ssh</code>) can sign in.
            </div>

            <v-select
              v-model="draft.ssh_account_mode"
              :disabled="!mayGrantSsh"
              :items="accountOptions"
              label="Key-list sessions run as"
              density="compact"
              variant="outlined"
              clearable
              hide-details
              class="mb-1"
            />
            <div class="text-caption text-medium-emphasis mb-3 ml-1">
              Cleared = not managed. Unset <em>on the device</em> means a
              key-list session authenticates and then runs
              <strong>nothing</strong> — deliberately, so an unread setting
              cannot quietly hand out SYSTEM/root.
            </div>

            <v-text-field
              v-model="sshPortText"
              :disabled="!mayGrantSsh"
              label="SSH port (blank = not managed; the device's default is 2222)"
              density="compact"
              variant="outlined"
              type="number"
              hide-details
              class="mb-1"
            />
            <div class="text-caption text-medium-emphasis mb-3 ml-1">
              2222 rather than 22 so an existing <code>sshd</code> keeps serving
              the overlay address.
            </div>
          </div>
        </v-expand-transition>

        <div v-if="!mayGrantSsh" class="text-caption text-error mb-4 ml-1">
          You need the <strong>SSH_DEVICE</strong> permission to change any of
          these. Handing out authorized keys or an account mode is granting SSH
          just as much as flipping the switch is.
        </div>

        <!-- ── Video encoders (FR-77) ───────────────────────────────────── -->
        <div class="text-subtitle-2 mb-1 mt-2">Video encoders</div>
        <v-text-field
          v-model="encoderDenyText"
          label="Encoder cells to deny (encoder_cells_deny)"
          placeholder="hevc_qsv:yuv444, hevc_vaapi:yuv444"
          density="compact"
          variant="outlined"
          hide-details
          persistent-placeholder
          class="mb-1"
        />
        <div class="text-caption text-medium-emphasis mb-4 ml-1">
          Comma-separated <code>name:chroma</code> cells the device must not
          open or advertise — the cell matrix's kill switch. Blank = not
          managed (the device keeps its own list, built-in
          <code>hevc_qsv:yuv444, hevc_vaapi:yuv444</code>);
          <code>none</code> = deny nothing. It only ever removes cells, so no
          extra permission bit; takes effect at the next daemon restart.
        </div>
        <v-text-field
          v-model="fpsDenyText"
          label="Frame rates to deny (fps_deny)"
          placeholder="hevc_qsv:120, *:144"
          density="compact"
          variant="outlined"
          hide-details
          persistent-placeholder
          class="mb-1"
        />
        <div class="text-caption text-medium-emphasis mb-4 ml-1">
          Comma-separated <code>name:fps</code> rates above 60 the device must
          not grant, <code>*</code> for every encoder. Blank = not managed (the
          device keeps its own, which denies nothing unless set there);
          <code>none</code> = deny nothing. It only ever removes rates, so no
          extra permission bit; takes effect at the next daemon restart.
        </div>
        <v-text-field
          v-model="zeroCopyDenyText"
          label="GPU-input cells to deny (zero_copy_deny)"
          placeholder="hevc_qsv:gpu, av1_nvenc:gpu"
          density="compact"
          variant="outlined"
          hide-details
          persistent-placeholder
          class="mb-1"
        />
        <div class="text-caption text-medium-emphasis mb-4 ml-1">
          Comma-separated <code>name:gpu</code> entries: encoders that must not
          take captured frames straight from the GPU, and take them through
          memory as before. The kill switch for a GPU-input cell that misbehaves
          on a driver. Blank = not managed (the device keeps its own, which
          denies nothing unless set there); <code>none</code> = deny nothing.
          It only ever removes, so no extra permission bit; takes effect at the
          next daemon restart. Turning the GPU path on is the device's own
          setting, and cannot be pushed.
        </div>
        <v-text-field
          v-model="mediaLegacyText"
          label="Media paths back on their old code (rc_media_legacy)"
          placeholder="media_plan"
          density="compact"
          variant="outlined"
          hide-details
          persistent-placeholder
          class="mb-1"
        />
        <div class="text-caption text-medium-emphasis mb-4 ml-1">
          Comma-separated media path names, one per stage of the remote-desktop
          pipeline's rebuild (FR-135): each one sends the device's sessions back
          to that stage's old code. The kill switch for a new stage that
          misbehaves. Whole names only; a name the device's build does not know
          is ignored. Blank = not managed (the device keeps its own);
          <code>none</code> = no entries, which also clears an entry set on the
          device itself. It can send sessions back to old code or clear the
          list, never turn a new stage on early, so no extra permission bit; it
          applies from the device's next session, with no restart. Turning a new
          stage on early is the canary list below, and this list beats it. A
          device whose roomlerd predates this key ignores it and reports the push
          applied.
        </div>
        <v-text-field
          v-model="mediaCanaryText"
          label="Media paths on their new code early (rc_media_canary)"
          placeholder="capture_wait"
          density="compact"
          variant="outlined"
          hide-details
          persistent-placeholder
          class="mb-1"
        />
        <div class="text-caption text-medium-emphasis mb-2 ml-1">
          The canary: comma-separated media path names whose new code the
          device's sessions run before a release turns it on. Adding a name runs
          new code in a SYSTEM or root process before its field proof, so it
          takes an ADMINISTRATOR, and a device whose roomlerd says it takes the
          list; taking names away (a shorter list, or <code>none</code>) is any
          device admin's. Blank = not managed: the device keeps what its file
          holds, a name pushed earlier included, so the kill is
          <code>none</code>, never a blank box. <code>none</code> = no entries,
          which also clears an entry set on the device itself. It applies from
          the device's next session, with no restart. A roomlerd that predates
          the list ignores it either way, so the kill there is
          <code>rc_media_legacy</code> above. A name a session ran when
          roomlerd last ended without a clean stop (a crash, a power loss, an OS
          restart) is held by the device's crash guard: every session runs that
          path's old code until a push stops naming it (an edit on the device
          itself lifts only a name no push named), and naming it again is a new
          add.
        </div>
        <v-alert
          v-if="canaryAddRefusal"
          type="warning"
          variant="tonal"
          density="compact"
          class="mb-4"
          icon="mdi-shield-lock-outline"
        >
          {{ canaryAddRefusal }}
        </v-alert>
        <div v-else class="mb-2" />
        <!-- FR-130 P1b — four states, because a tribool key has three and a
             request adds "not managed". Cleared and "default" differ: the
             first leaves the device's value alone, the second clears it. -->
        <v-select
          v-model="colorDescriptionChoice"
          :items="colorDescriptionOptions"
          label="Colour description (color_description)"
          density="compact"
          variant="outlined"
          clearable
          hide-details
          class="mb-1"
        />
        <div class="text-caption text-medium-emphasis mb-4 ml-1">
          Whether the device's encoders tell the decoder the colour (BT.601,
          limited range) they converted with. <strong>Off</strong> is the
          kill switch for a viewer or player that misreads it: the stream goes
          back to what roomlerd sent before. Cleared = not managed, and the
          device keeps its own value, so after an Off choose the default
          before you stop managing it. It grants nothing, so no extra
          permission bit; takes effect at the next daemon restart.
        </div>
        <!-- #4947 — the IPv6 host switch, in the colour description's four
             states: cleared (not managed), the built-in default, off, on. -->
        <v-select
          v-model="iceHostIpv6Choice"
          :items="iceHostIpv6Options"
          label="IPv6 host candidates (ice_host_ipv6)"
          density="compact"
          variant="outlined"
          clearable
          hide-details
          class="mb-1"
        />
        <div class="text-caption text-medium-emphasis mb-4 ml-1">
          Whether the device's remote-desktop sessions and tunnels offer host
          candidates on its IPv6 addresses. <strong>Off</strong> is the lever
          for a network whose IPv6 path misbehaves: the device offers none on
          an IPv6 address, and its IPv4 host, server-reflexive and relay
          candidates stay as they are. Nothing that keeps the device reachable
          reads it (the control connection, remote execution, SSH, the
          overlay), so a push cannot take the device offline. A session can
          still lose its path: on a device with no IPv4 address, Off leaves
          remote desktop and data-channel tunnels only a server-reflexive
          candidate on IPv6 and a relay over TCP (TURNS), each only where its
          server is reachable over IPv6, and no path at all where neither is.
          <strong>On</strong> pins the value, where the built-in default
          follows each release: should a release turn the default off, a
          device pushed On stays on. On, or the built-in default, also undoes
          an Off set on the device itself (<code>roomler config set</code>): a
          device that opted in to remote config accepts both, as it accepts a
          push of remote execution. An Off in the daemon's environment
          (<code>ROOMLERD_ICE_HOST_IPV6=0</code>) beats every push.
          Cleared = not managed, and the device keeps its own value, so after
          an Off choose the default before you stop managing it. It grants
          nothing, so no extra permission bit; takes effect at the next daemon
          restart. A value set in the daemon's environment
          (<code>ROOMLERD_ICE_HOST_IPV6</code>) still wins over a push to its
          row, and the device reports the push applied. On a Mac shown as two
          rows, the person's sessions offer IPv6 host candidates only while
          both rows say on, so an On pushed to one row reads applied and
          leaves them off while the other says Off. A device whose roomlerd
          predates this key ignores it and reports the push applied.
        </div>

        <!-- The combination checks. Each is a key-list session that would sign
             in and then run nothing, caught here rather than discovered later
             by someone whose ssh does nothing. An empty key list is not one:
             server grants (`roomler ssh`) still sign in (#4325). -->
        <v-alert
          v-for="w in combinationWarnings"
          :key="w"
          type="warning"
          variant="tonal"
          density="compact"
          class="mb-2"
          icon="mdi-alert-outline"
        >
          {{ w }}
        </v-alert>

        <!-- The gates this dialog cannot reach, in the order the device
             evaluates them. Without these an admin sets everything here and is
             left wondering why nothing happened. -->
        <v-alert
          v-if="orgExecDisabled && draft.exec_enabled === true"
          type="info"
          variant="tonal"
          density="compact"
          class="mb-2"
        >
          Remote execution is switched off for the whole organization, so this
          device will still refuse. An org owner enables it in Settings.
        </v-alert>
        <v-alert
          v-if="orgSshDisabled && draft.ssh_enabled === true"
          type="info"
          variant="tonal"
          density="compact"
          class="mb-2"
        >
          SSH is switched off for the whole organization — a separate switch
          from remote execution. An org owner enables it in Settings.
        </v-alert>

        <v-alert
          v-if="error"
          type="error"
          variant="tonal"
          density="compact"
          class="mt-2"
        >
          {{ error }}
        </v-alert>
      </v-card-text>

      <!-- Wraps: three buttons in one row overflowed a phone to the LEFT
           (the dialog right-aligns its actions), clipping "Stop managing". -->
      <v-card-actions class="flex-wrap">
        <v-btn
          v-if="hasRequest"
          variant="text"
          color="error"
          :loading="clearing"
          @click="clearAll"
        >
          Stop managing
        </v-btn>
        <v-spacer />
        <v-btn variant="text" @click="close">Cancel</v-btn>
        <v-btn
          color="primary"
          :loading="saving"
          :disabled="!dirty || !!canaryAddRefusal"
          @click="save"
        >
          Request
        </v-btn>
      </v-card-actions>
    </v-card>
  </v-dialog>
</template>

<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { ApiError } from '@/api/client'
import { useResponsiveDialog } from '@/composables/useResponsiveDialog'
import { deviceLabel } from '@/composables/useHideDeviceName'
import { useAgentStore, type Agent, type DesiredConfig } from '@/stores/agents'
import { useTenantStore } from '@/stores/tenant'
import { canAddMediaCanary, canGrantDeviceExec, canGrantDeviceSsh } from '@/utils/permissions'
import { triboolChoice, triboolWord } from '@/utils/managedTribool'
import { VERSION_NOT_REPORTED, reportedVersion } from '@/utils/deviceVersion'
import ManagedSwitch from './ManagedSwitch.vue'

const props = defineProps<{
  modelValue: boolean
  tenantId: string
  agent: Agent
}>()

const emit = defineEmits<{
  (e: 'update:modelValue', v: boolean): void
  (e: 'saved'): void
}>()

const { fullscreen } = useResponsiveDialog()
const open = computed({
  get: () => props.modelValue,
  set: (v) => emit('update:modelValue', v),
})

const agentStore = useAgentStore()
const tenantStore = useTenantStore()
const saving = ref(false)
const clearing = ref(false)
const error = ref('')
const sshDetailsTouched = ref(false)
const agent = computed(() => props.agent)
/** #3565 — the daemon's own version for the explanations below, or a plain
 *  "not reported yet" while it has not reported one. */
const daemonVersion = computed(
  () => reportedVersion(agent.value?.agent_version) ?? `(version ${VERSION_NOT_REPORTED})`,
)

/** Only the managed keys. `undefined` is "leave the device alone", which is
 *  why every field is optional rather than defaulted — a struct of plain
 *  values could not say "don't touch the rest", so toggling exec would
 *  silently assert a value for every other key on the surface. */
type Draft = Omit<DesiredConfig, 'revision' | 'updated_by' | 'updated_at'>

const draft = ref<Draft>({})
const original = ref('')

/** You cannot grant a permission you do not hold (#600/#605). The server
 *  enforces this in `remote_config::decide`; mirroring it here only avoids
 *  offering a control whose save would 403. */
const mayGrantExec = computed(() =>
  canGrantDeviceExec(tenantStore.myPermissions, tenantStore.isOwner),
)
const mayGrantSsh = computed(() =>
  canGrantDeviceSsh(tenantStore.myPermissions, tenantStore.isOwner),
)

/** Show the SSH details whenever ANY ssh key is under management — not just
 *  when `ssh_enabled` is.
 *
 *  Keying this on `ssh_enabled` alone hid keys that were being pushed: a device
 *  managed as "authorized keys, but leave the switch alone" opened with the
 *  section collapsed, so an operator could neither see nor edit them — and the
 *  draft still carried them, so saving silently re-asserted a list they had
 *  never been shown. */
const sshDetailsShown = computed(
  () =>
    sshDetailsTouched.value ||
    draft.value.ssh_enabled !== undefined ||
    draft.value.ssh_authorized_keys !== undefined ||
    draft.value.ssh_account_mode !== undefined ||
    draft.value.ssh_port !== undefined,
)

const orgExecDisabled = computed(() => agentStore.orgExecEnabled === false)
const orgSshDisabled = computed(() => agentStore.orgSshEnabled === false)

const remoteConfig = computed(() => agent.value?.remote_config)
const report = computed(() => remoteConfig.value?.report)
const hasRequest = computed(() => !!remoteConfig.value)

/** Only the keys the device confirmed for the CURRENT revision. A report about
 *  an older revision describes a different request, and showing its key lists
 *  next to this one's switches would attribute them to the wrong change. */
const reportedKeys = computed(() => {
  const r = report.value
  const fresh = r && r.revision === remoteConfig.value?.desired.revision
  return {
    live: fresh ? r.live : [],
    needsRestart: fresh ? r.needs_restart : [],
    held: fresh ? (r.held ?? []) : [],
  }
})

/** One line per state, each naming the ACTION the reader can take. "It didn't
 *  work" is not a status; "set this key on the host" is. */
const status = computed<{ type: 'success' | 'info' | 'warning' | 'error'; icon: string; title: string; detail: string } | null>(() => {
  const rc = remoteConfig.value
  if (!rc) return null
  switch (rc.state) {
    case 'applied':
      return {
        type: 'success',
        icon: 'mdi-check-circle-outline',
        title: 'Applied',
        detail: 'The device confirmed this configuration and it is in force.',
      }
    case 'needs_restart':
      return {
        type: 'warning',
        icon: 'mdi-restart-alert',
        title: 'Saved on the device — restart required',
        detail:
          'These keys are written to disk but not yet in effect. The SSH server is spliced into the packet path when the daemon starts, so it will not serve sessions until then.',
      }
    case 'held':
      return {
        type: 'warning',
        icon: 'mdi-shield-alert-outline',
        title: 'Applied — the crash guard holds a canary entry',
        detail:
          'The device took this configuration, but a session ran the media paths below when roomlerd last ended without a clean stop (a crash, a power loss or an OS restart). Every session runs their old code until a pushed canary list stops naming them; an edit on the device itself does not lift a name a push named. To lift one, take it out of the list (or set it to none) while the device is online. Naming it again is a new add, and an administrator’s call.',
      }
    case 'refused':
      return {
        type: 'warning',
        icon: 'mdi-hand-back-left-outline',
        title:
          report.value?.outcome === 'not_primary'
            ? 'Refused — this organization is a secondary on that host'
            : 'Refused — the device has not opted in',
        detail:
          report.value?.outcome === 'not_primary'
            ? 'These keys are machine-wide, so only the device’s primary enrollment may change them. Ask an admin of that organization, or configure the host directly.'
            : 'Someone with access to the machine must run `roomler config set remote_config_enabled true` on it. That switch cannot be set from here — which is the point: it is what keeps a compromised server from opening your devices.',
      }
    case 'failed':
      return {
        type: 'error',
        icon: 'mdi-alert-circle-outline',
        title: 'The device tried and failed',
        detail: 'It could not write its configuration. Usually a permissions or disk problem on the host.',
      }
    case 'pending':
      return {
        type: 'info',
        icon: 'mdi-clock-outline',
        title: 'Waiting for the device',
        detail:
          'Requested. A connected device answers within seconds, and an offline device picks this up when it next connects — nothing needs re-sending.',
      }
    case 'reports_unsupported':
      return {
        type: 'info',
        icon: 'mdi-help-circle-outline',
        title: 'This device cannot report back',
        detail: `roomlerd ${daemonVersion.value} understands a pushed configuration but not how to say what it did with it. It may well have applied this — there is no way to tell from here. Update the device to find out.`,
      }
    case 'push_unsupported':
      return {
        type: 'warning',
        icon: 'mdi-update',
        title: 'This device is too old',
        detail: `roomlerd ${daemonVersion.value} predates remote configuration, so nothing is sent to it at all. Update it, or set these keys on the host directly.`,
      }
    default:
      return null
  }
})

/** Combinations whose key-list sessions sign in and then run nothing. A
 *  server grant (`roomler ssh`) is tried before the key list and needs no key
 *  and no account mode on the device, so an empty key list is not one of them
 *  (#4325): it leaves the device to server grants, its default. */
const combinationWarnings = computed<string[]>(() => {
  const out: string[] = []
  const d = draft.value
  if (d.ssh_enabled === true) {
    const keys = d.ssh_authorized_keys
    if (keys === undefined && !d.ssh_account_mode) {
      out.push(
        'If the device lists keys of its own and has no account mode, a key-list session authenticates and then runs nothing. Server grants (roomler ssh) need neither keys nor an account mode.',
      )
    } else if (keys && keys.length > 0 && !d.ssh_account_mode) {
      out.push(
        'You are sending keys but not an account mode. A key-list session on a device whose account mode is unset authenticates and then runs nothing.',
      )
    }
  }
  return out
})

const authorizedKeysText = computed({
  get: () => (draft.value.ssh_authorized_keys ?? []).join('\n'),
  set: (v: string) => {
    sshDetailsTouched.value = true
    // A blank box is an EMPTY LIST, not "unmanaged" — the user typed into it.
    // Unmanaged is expressed by never touching it, which is why the getter
    // renders `undefined` as '' and this setter only ever runs on input.
    draft.value.ssh_authorized_keys = v
      .split('\n')
      .map((l) => l.trim())
      .filter((l) => l.length > 0)
  },
})

const sshPortText = computed({
  get: () => (draft.value.ssh_port === undefined ? '' : String(draft.value.ssh_port)),
  set: (v: string) => {
    sshDetailsTouched.value = true
    const n = Number.parseInt(v, 10)
    draft.value.ssh_port = v.trim() === '' || Number.isNaN(n) ? undefined : n
  },
})


/** FR-77 — the cell denylist. A blank box is "not managed" (undefined), so
 *  clearing it hands the key back to the device; the word `none` is how an
 *  operator says "deny nothing" (a config key cannot carry an empty list). */
const encoderDenyText = computed({
  get: () => draft.value.encoder_cells_deny ?? '',
  set: (v: string) => {
    const t = v.trim()
    draft.value.encoder_cells_deny = t === '' ? undefined : t
  },
})
/** FR-119 P2b — the frame-rate denylist, the same shape: a blank box is "not
 *  managed", and `none` says "deny nothing". */
const fpsDenyText = computed({
  get: () => draft.value.fps_deny ?? '',
  set: (v: string) => {
    const t = v.trim()
    draft.value.fps_deny = t === '' ? undefined : t
  },
})
/** FR-132 P1 — the GPU-input denylist, the same shape again: a blank box is
 *  "not managed", and `none` says "deny nothing". */
const zeroCopyDenyText = computed({
  get: () => draft.value.zero_copy_deny ?? '',
  set: (v: string) => {
    const t = v.trim()
    draft.value.zero_copy_deny = t === '' ? undefined : t
  },
})
/** FR-135 §7.1 — the media paths sent back to their old code, the same shape
 *  again: a blank box is "not managed", and `none` says "no entries". */
const mediaLegacyText = computed({
  get: () => draft.value.rc_media_legacy ?? '',
  set: (v: string) => {
    const t = v.trim()
    draft.value.rc_media_legacy = t === '' ? undefined : t
  },
})
/** FR-167 D23 — the canary list, the same shape: a blank box is "not
 *  managed", and `none` says "no entries". */
const mediaCanaryText = computed({
  get: () => draft.value.rc_media_canary ?? '',
  set: (v: string) => {
    const t = v.trim()
    draft.value.rc_media_canary = t === '' ? undefined : t
  },
})
/** The names of a media-path list as the server reads them
 *  (`models::media_path_names`): whole names, `none` and blanks dropped. */
function mediaPathNames(v: string | undefined): Set<string> {
  return new Set(
    (v ?? '')
      .split(',')
      .map((e) => e.trim())
      .filter((e) => e !== '' && e !== 'none'),
  )
}
/** The names this request ADDS to the stored canary list, the set the server
 *  asks ADMINISTRATOR for (`DesiredConfig::adds_media_canary`). From not
 *  managed, every name is one. */
const canaryAdds = computed(() => {
  const stored = mediaPathNames(remoteConfig.value?.desired.rc_media_canary)
  return [...mediaPathNames(draft.value.rc_media_canary)].filter((n) => !stored.has(n))
})
const mayAddMediaCanary = computed(() =>
  canAddMediaCanary(tenantStore.myPermissions, tenantStore.isOwner),
)
/** The device's last hello says it takes a pushed canary list. By equality,
 *  as the server matches it: a longer verb is not this one. */
const deviceTakesCanary = computed(
  () => agent.value?.capabilities?.rpc?.includes('media-canary') === true,
)
/** The server's note: the stored request manages `rc_media_canary` and this
 *  device's daemon cannot read it, so the list does nothing there in either
 *  direction (`remote_config_view`'s `ignored`). */
const ignoresCanary = computed(
  () => remoteConfig.value?.ignored?.includes('rc_media_canary') === true,
)
/** Why the server would refuse this request's canary add, before it is
 *  sent: the bit first, as the server asks it. `null` when nothing is added,
 *  so a take-away is never stopped here. */
const canaryAddRefusal = computed<string | null>(() => {
  const added = canaryAdds.value
  if (added.length === 0) return null
  if (!mayAddMediaCanary.value) {
    return `Adding ${added.join(', ')} to the canary list turns new code on early on a SYSTEM or root process, which takes an ADMINISTRATOR. You can take names away, or set it to none.`
  }
  if (!deviceTakesCanary.value) {
    return `roomlerd ${daemonVersion.value} on this device cannot take a pushed canary list: it would ignore ${added.join(', ')} and report the push applied, with no crash guard. Update the device first. On this version the list does nothing in either direction; rc_media_legacy sends a path back to its old code.`
  }
  return null
})
/** FR-130 P1b — the colour-description switch. A cleared select is "not
 *  managed"; "default" sends `''`, which clears the device's key. */
const colorDescriptionChoice = computed({
  get: () => triboolChoice(draft.value.color_description),
  set: (v: unknown) => {
    draft.value.color_description = triboolWord(v)
  },
})
const colorDescriptionOptions = [
  { title: 'Off: no colour description, as earlier roomlerd versions sent', value: 'off' },
  { title: 'On: describe the colour', value: 'on' },
  { title: 'The device’s built-in default (on)', value: 'default' },
]
/** #4947 — the IPv6 host switch, read and written as the colour description
 *  is: a cleared select is "not managed", and "default" sends `''`. */
const iceHostIpv6Choice = computed({
  get: () => triboolChoice(draft.value.ice_host_ipv6),
  set: (v: unknown) => {
    draft.value.ice_host_ipv6 = triboolWord(v)
  },
})
const iceHostIpv6Options = [
  { title: 'Off: no host candidates on IPv6 addresses', value: 'off' },
  { title: 'On: host candidates on IPv6 addresses', value: 'on' },
  { title: 'The device’s built-in default (on)', value: 'default' },
]
const accountOptions = [
  { title: 'The signed-in user at the device', value: 'console_user' },
  { title: 'The daemon account (root, or on Windows roomlerd\'s own)', value: 'daemon' },
]

const dirty = computed(() => JSON.stringify(draft.value) !== original.value)

/** Fill the draft from the device's desired config on every open. Immediate
 *  (#3156): AgentsSection mounts this dialog with `v-if` and opens it in the
 *  same tick, so the first open MOUNTS it open and a lazy watch never fired:
 *  the draft started empty and a Request dropped every key already managed.
 *  It runs during setup, so it must stay below everything it reads. */
watch(
  () => props.modelValue,
  (v) => {
    if (!v) return
    error.value = ''
    sshDetailsTouched.value = false
    const d = remoteConfig.value?.desired
    draft.value = {
      exec_enabled: d?.exec_enabled,
      ssh_enabled: d?.ssh_enabled,
      ssh_authorized_keys: d?.ssh_authorized_keys,
      ssh_account_mode: d?.ssh_account_mode,
      ssh_port: d?.ssh_port,
      encoder_cells_deny: d?.encoder_cells_deny,
      fps_deny: d?.fps_deny,
      color_description: d?.color_description,
      zero_copy_deny: d?.zero_copy_deny,
      rc_media_legacy: d?.rc_media_legacy,
      rc_media_canary: d?.rc_media_canary,
      ice_host_ipv6: d?.ice_host_ipv6,
    }
    original.value = JSON.stringify(draft.value)
    // #4332 — this org's switches, not any: a switch that holds another org's
    // value is not unset.
    void agentStore.ensureOrgExecEnabled(props.tenantId)
    void agentStore.ensureOrgSshEnabled(props.tenantId)
  },
  { immediate: true },
)

async function submit(body: Draft) {
  error.value = ''
  try {
    await agentStore.updateDesiredConfig(props.tenantId, agent.value.id, body)
    emit('saved')
    open.value = false
  } catch (e) {
    // A 403 here is the "you cannot grant what you do not hold" rule, and the
    // dialog stays OPEN so the admin sees which bit they are missing rather
    // than walking away believing the change landed.
    error.value = e instanceof Error ? e.message : 'Could not record the request.'
    // FR-167 D23 — a 409 is another change stored while this one was on its
    // way, and nothing of this one was. Reload the device's row so the status
    // shows what is stored now; the draft stays the admin's, and saving again
    // is decided against the new request.
    if (e instanceof ApiError && e.status === 409) {
      void agentStore.fetchAgent(props.tenantId, agent.value.id).catch(() => {})
    }
  }
}

async function save() {
  saving.value = true
  try {
    await submit(draft.value)
  } finally {
    saving.value = false
  }
}

/** Stop managing every key — an empty request, which the device reads as
 *  "nothing to reconcile". Deliberately NOT the same as switching everything
 *  off: this leaves the device with whatever it has, which is what an operator
 *  handing a machine back to its owner actually wants. */
async function clearAll() {
  clearing.value = true
  try {
    await submit({})
  } finally {
    clearing.value = false
  }
}

function close() {
  open.value = false
}
</script>
