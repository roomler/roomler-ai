<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- Copyright (C) 2026 G ROX EOOD -->
<template>
  <v-dialog v-model="open" max-width="640" scrollable :fullscreen="fullscreen">
    <v-card>
      <v-card-title class="d-flex align-center">
        <v-icon icon="mdi-cloud-upload-outline" color="primary" class="mr-2" />
        <span class="text-truncate" style="min-width: 0">Update push from this device — {{ deviceLabel(agent) }}</span>
      </v-card-title>

      <v-card-text>
        <!-- FR-168 — what the switch grants, said beside it. -->
        <v-alert
          type="warning"
          variant="tonal"
          density="compact"
          class="mb-4"
          icon="mdi-shield-alert-outline"
        >
          On, anyone with <strong>root</strong> (or an administrator on
          Windows) on this device can push the roomler update to other devices
          of this organization with <code>roomler update push</code>, as this
          device's owner, while the owner holds the <em>Manage devices</em> permission. Only a
          device that waits for its live work is pushed; every push is
          recorded.
        </v-alert>

        <!-- The flag means something only where the CLI's verb reaches the
             daemon's system socket: a system install. The scope is the
             device's own claim at enrollment, so this warns and never
             refuses. -->
        <v-alert
          :type="systemInstall ? 'info' : 'error'"
          variant="tonal"
          density="compact"
          class="mb-4"
          data-testid="cli-origin-scope"
        >
          <template v-if="systemInstall">
            This device says it runs as a system service: the flag works only
            from its root (or administrator) command line.
          </template>
          <template v-else>
            This device says it runs as <strong>{{ scopeWords }}</strong>, not
            as a system service. Turn this on only for a build or release host
            you control: the flag is meant for a system install, where only
            root reaches the verb.
          </template>
        </v-alert>

        <v-switch
          v-model="updatePush"
          color="primary"
          inset
          hide-details
          label="Allow update push from this device's root CLI"
          data-testid="cli-origin-update-push"
        />

        <v-alert v-if="error" type="error" variant="tonal" density="compact" class="mt-4">
          {{ error }}
        </v-alert>
      </v-card-text>

      <v-card-actions>
        <v-spacer />
        <v-btn variant="text" @click="close">Cancel</v-btn>
        <v-btn color="primary" :loading="saving" data-testid="cli-origin-save" @click="save">Save</v-btn>
      </v-card-actions>
    </v-card>
  </v-dialog>
</template>

<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import { useResponsiveDialog } from '@/composables/useResponsiveDialog'
import { deviceLabel } from '@/composables/useHideDeviceName'
import { useAgentStore, type Agent } from '@/stores/agents'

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
const agent = computed(() => props.agent)
const saving = ref(false)
const error = ref<string | null>(null)
const updatePush = ref(false)

const scope = computed(() => agent.value?.install?.scope ?? 'unknown')
const systemInstall = computed(() => scope.value === 'system')
const scopeWords = computed(() => {
  switch (scope.value) {
    case 'per-user':
      return 'a per-user install'
    case 'attended':
      return 'an attended install'
    default:
      return 'an install of unknown kind'
  }
})

/** Fill from the stored flag on every open. Immediate, as ExecPolicyDialog's
 *  (#3156): the page mounts this with `v-if` and opens it in the same tick. */
watch(
  () => props.modelValue,
  (v) => {
    if (!v) return
    updatePush.value = !!agent.value?.cli_origin?.update_push
    error.value = null
  },
  { immediate: true },
)

async function save() {
  saving.value = true
  error.value = null
  try {
    await agentStore.setCliOrigin(props.tenantId, agent.value.id, { update_push: updatePush.value })
    emit('saved')
    open.value = false
  } catch (e) {
    error.value = (e as Error).message
  } finally {
    saving.value = false
  }
}

function close() {
  open.value = false
}
</script>
