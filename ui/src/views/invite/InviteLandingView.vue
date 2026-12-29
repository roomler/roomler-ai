<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- Copyright (C) 2026 G ROX EOOD -->
<template>
  <v-container class="fill-height pa-2 pa-md-4 pa-xl-6 page-no-sideways" fluid>
    <v-row align="center" justify="center">
      <v-col cols="12" sm="8" md="5">
        <v-card class="pa-4 pa-md-6">
          <!-- Loading -->
          <div v-if="inviteStore.loading" class="text-center py-4 py-md-8">
            <v-progress-circular indeterminate color="primary" />
            <p class="mt-4 text-body-1">Loading invite...</p>
          </div>

          <!-- Error -->
          <div v-else-if="inviteStore.error" class="text-center py-4 py-md-8">
            <v-icon size="64" color="error">mdi-alert-circle</v-icon>
            <p class="mt-4 text-h6">Invite not found</p>
            <p class="text-body-2 text-medium-emphasis">
              This invite link may be invalid or expired.
            </p>
            <v-btn color="primary" to="/login" class="mt-4">Go to Login</v-btn>
          </div>

          <!-- Invite info loaded -->
          <template v-else-if="info">
            <v-card-title class="text-center text-h5 mb-2">
              <v-icon color="primary" class="mr-2">mdi-account-plus</v-icon>
              You're invited!
            </v-card-title>

            <v-card-subtitle class="text-center mb-4">
              Join <strong>{{ info.tenant_name }}</strong>
            </v-card-subtitle>

            <v-card-text class="text-center text-body-1 mb-4">
              <v-icon size="20" class="mr-1">mdi-account</v-icon>
              Invited by <strong>{{ info.inviter_name }}</strong>
            </v-card-text>

            <!-- Only a new invitation helps: ask for one (#5442) -->
            <template v-if="needsNew">
              <v-alert v-if="!info.is_valid" type="warning" variant="tonal" class="mb-4">
                This invite is no longer valid{{ info.ask_again ? ` (${info.ask_again})` : '' }}.
              </v-alert>
              <v-alert v-else type="warning" variant="tonal" class="mb-4">
                {{ acceptError ?? 'This invite can no longer be accepted.' }}
              </v-alert>
              <v-alert v-if="info.asked" type="success" variant="tonal">
                Your request was sent. You can join once somebody sends you a new invitation.
              </v-alert>
              <template v-else>
                <v-alert v-if="askError" type="error" density="compact" class="mb-4">
                  {{ askError }}
                </v-alert>
                <p class="text-body-2 text-medium-emphasis mb-4">
                  The sender, or an administrator of the organization, gets your name and email
                  address.
                </p>
                <v-btn color="primary" block size="large" :loading="asking" @click="handleAsk">
                  Ask for a new invitation
                </v-btn>
              </template>
            </template>

            <!-- Invalid invite -->
            <template v-else-if="!info.is_valid">
              <v-alert type="warning" variant="tonal" class="mb-4">
                <!-- Nothing writes `expired`: past its day an invite still reads `active`. -->
                This invite is no longer valid{{ info.status === 'active' ? '' : ` (${info.status})` }}.
              </v-alert>
              <!-- The answer to a request that the page then stopped offering. -->
              <v-alert v-if="askError" type="error" density="compact">{{ askError }}</v-alert>
              <v-btn
                v-if="!auth.isAuthenticated"
                color="primary"
                block
                size="large"
                :to="`/login?invite=${code}`"
              >
                Sign in to ask for a new invitation
              </v-btn>
            </template>

            <!-- Already a member -->
            <template v-else-if="info.already_member">
              <v-alert type="info" variant="tonal" class="mb-4">
                You're already a member of this tenant.
              </v-alert>
              <v-btn
                color="primary"
                block
                size="large"
                :to="tenantRoute"
              >
                Go to {{ info.tenant_name }}
              </v-btn>
            </template>

            <!-- Authenticated + valid: Accept button -->
            <template v-else-if="auth.isAuthenticated">
              <v-alert v-if="acceptError" type="error" density="compact" class="mb-4">
                {{ acceptError }}
              </v-alert>
              <v-btn
                color="primary"
                block
                size="large"
                :loading="accepting"
                @click="handleAccept"
              >
                Accept & Join
              </v-btn>
            </template>

            <!-- Not authenticated: Register / Login buttons -->
            <template v-else>
              <div class="d-flex flex-column ga-3">
                <v-btn
                  color="primary"
                  block
                  size="large"
                  :to="`/register?invite=${code}`"
                >
                  Register to Join
                </v-btn>
                <v-btn
                  variant="outlined"
                  block
                  size="large"
                  :to="`/login?invite=${code}`"
                >
                  Login to Join
                </v-btn>
              </div>
            </template>
          </template>
        </v-card>
      </v-col>
    </v-row>
  </v-container>
</template>

<script setup lang="ts">
import { ref, computed, onMounted } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { useInviteStore } from '@/stores/invite'
import { useAuthStore } from '@/stores/auth'

const route = useRoute()
const router = useRouter()
const inviteStore = useInviteStore()
const auth = useAuthStore()

const code = computed(() => route.params.code as string)
const info = computed(() => inviteStore.inviteInfo)
const accepting = ref(false)
const acceptError = ref<string | null>(null)
const asking = ref(false)
const askError = ref<string | null>(null)

/** The server's word, never the sentence of a refusal. An older server sends
 *  none, and the page offers what it always did.
 *
 *  A session that ran out is answered as signed out, without `already_member`,
 *  which every server sends to a person it knows. Asking renews the session or
 *  leads to the sign-in page and back, so an invite that is over offers it. */
const needsNew = computed(() => {
  const i = info.value
  if (!i || i.already_member) return false
  return !!i.ask_again || (auth.isAuthenticated && !i.is_valid && i.already_member === undefined)
})

const tenantRoute = computed(() => {
  // Route by tenant_id (the server now sends it); older servers without
  // the field fall back to the org picker at '/' — never the broken
  // `/tenant/` 404 this used to produce.
  const id = info.value?.tenant_id
  return id ? `/tenant/${id}` : '/'
})

async function handleAccept() {
  accepting.value = true
  acceptError.value = null
  askError.value = null
  try {
    const result = await inviteStore.acceptInvite(code.value)
    // Spent: a later sign-in in this tab must not come back to it (#5405).
    sessionStorage.removeItem('pending_invite_code')
    router.push(`/tenant/${result.tenant_id}`)
  } catch (e) {
    acceptError.value = (e as Error).message
    // The refusal may be one only a new invitation answers.
    await inviteStore.refreshInviteInfo(code.value)
  } finally {
    accepting.value = false
  }
}

async function handleAsk() {
  asking.value = true
  askError.value = null
  try {
    await inviteStore.askForInvite(code.value)
  } catch (e) {
    askError.value = (e as Error).message
    // The invite may work again, or the person may be a member by now: what an
    // earlier accept was told is over either way.
    acceptError.value = null
    await inviteStore.refreshInviteInfo(code.value)
  } finally {
    asking.value = false
  }
}

onMounted(() => {
  // Store the invite code in sessionStorage for auth flow
  sessionStorage.setItem('pending_invite_code', code.value)
  inviteStore.fetchInviteInfo(code.value)
})
</script>
