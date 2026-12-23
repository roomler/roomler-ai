<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- Copyright (C) 2026 G ROX EOOD -->
<!-- #4214 — a chip that stands for an id: the whole id is in its title, and a
     click, a tap, Enter or Space copies it. A touch screen shows no title, so
     the copy is its way to the whole id. Without an id ("All nodes") it is a
     plain chip. Attributes (size, variant, class) land on the chip. -->
<template>
  <v-chip v-if="id" link role="button" append-icon="mdi-content-copy" :title="id" @click="copy(id)">
    <slot />
  </v-chip>
  <v-chip v-else><slot /></v-chip>
</template>

<script setup lang="ts">
import { useSnackbar } from '@/composables/useSnackbar'

defineProps<{ id?: string }>()
const { showSuccess, showError } = useSnackbar()

async function copy(id: string) {
  try {
    await navigator.clipboard.writeText(id)
    showSuccess('ID copied')
  } catch {
    // The browser refused, or the page has no clipboard: the id is readable here.
    showError(`Could not copy the ID ${id}`)
  }
}
</script>
