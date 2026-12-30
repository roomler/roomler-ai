<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- Copyright (C) 2026 G ROX EOOD -->
<template>
  <div class="conference-root">
    <div class="conference-row">
      <div class="conference-main-col">
        <!-- Call header -->
        <v-toolbar density="compact" flat>
          <v-toolbar-title>
            {{ roomStore.current?.name || 'Call' }}
          </v-toolbar-title>
          <v-spacer />
          <LayoutSwitcher
            v-if="joined"
            :prefs="layoutCtrl.prefs.value"
            @update:mode="layoutCtrl.setMode"
            @update:max-tiles="layoutCtrl.setMaxTiles"
            @update:hide-non-video="layoutCtrl.setHideNonVideo"
            @update:self-view-mode="layoutCtrl.setSelfViewMode"
          />
          <v-btn
            v-if="joined"
            :icon="showFiles ? 'mdi-folder' : 'mdi-folder-outline'"
            variant="text"
            :color="showFiles ? 'primary' : undefined"
            @click="toggleFiles"
          />
          <!-- Chat is room chat — usable before joining the call too
               (a refreshed /call page used to show no chat until re-join) -->
          <v-btn
            icon
            variant="text"
            :color="showChat ? 'primary' : undefined"
            :aria-label="chatDot ? 'Chat, new messages' : 'Chat'"
            data-testid="call-chat-toggle"
            @click="showChat = !showChat"
          >
            <v-badge :model-value="chatDot" dot color="error">
              <v-icon>{{ showChat ? 'mdi-message-text' : 'mdi-message-text-outline' }}</v-icon>
            </v-badge>
          </v-btn>
          <v-chip size="small" :color="statusColor">
            {{ roomStore.current?.conference_status }}
          </v-chip>
        </v-toolbar>

        <v-divider />

        <!-- Main content area. position-relative: below 960 px the chat and
             files panels overlay it instead of squeezing the video. -->
        <div class="flex-grow-1 d-flex overflow-hidden position-relative">
          <!-- Video grid -->
          <div class="flex-grow-1 d-flex align-center justify-center bg-black position-relative">
            <!-- Pre-join state -->
            <div v-if="!joined" class="text-center text-white">
              <v-icon size="64" class="mb-4">mdi-video</v-icon>
              <div class="text-h5">Ready to join?</div>
              <div class="mt-4" style="width: 300px; max-width: 100%; margin: 0 auto;">
                <v-select
                  v-model="conferenceStore.selectedAudioDeviceId"
                  :items="audioInputs"
                  item-title="label"
                  item-value="deviceId"
                  label="Microphone"
                  density="compact"
                  variant="outlined"
                  class="mb-2"
                  hide-details
                  theme="dark"
                />
                <v-select
                  v-model="conferenceStore.selectedVideoDeviceId"
                  :items="videoInputs"
                  item-title="label"
                  item-value="deviceId"
                  label="Camera"
                  density="compact"
                  variant="outlined"
                  class="mb-2"
                  hide-details
                  theme="dark"
                />
              </div>
              <v-btn
                color="primary"
                size="large"
                class="mt-4"
                :loading="joining"
                @click="handleJoin"
              >
                {{ $t('call.join') }}
              </v-btn>
            </div>

            <!-- Active call: dynamic layout -->
            <component
              v-else
              :is="layoutComponent"
              v-bind="layoutProps"
              @toggle-pin="handleTogglePin"
              @request-pip="handlePiP"
              @spotlight="handleSpotlight"
              @picture-black="handlePictureBlack"
              @visible="handleTileVisible"
            />

            <!-- FR-124 — YOUR camera is sending a black picture: said where you
                 look, not only on a small self-view tile. Closing it hides it
                 until the picture shows something and turns black again. -->
            <v-alert
              v-if="joined && localPictureBlack && !blackWarningClosed"
              class="black-picture-warning"
              type="warning"
              density="compact"
              variant="elevated"
              closable
              data-testid="black-picture-warning"
              @click:close="blackWarningClosed = true"
            >
              {{ $t('call.blackPicture') }}
            </v-alert>

            <!-- #5410 — the call's media connection failed: the store joins the
                 call again by itself, and says so here while it does. -->
            <v-alert
              v-if="joined && conferenceStore.mediaLink !== 'up'"
              class="media-link-notice"
              :type="conferenceStore.mediaLink === 'lost' ? 'error' : 'warning'"
              density="compact"
              variant="elevated"
              role="status"
              data-testid="media-link-notice"
            >
              {{ $t(conferenceStore.mediaLink === 'lost' ? 'call.mediaLost' : 'call.mediaReconnecting') }}
            </v-alert>
          </div>

          <!-- Files panel -->
          <ConferenceFilesPanel
            v-if="joined && showFiles"
            :tenant-id="tenantId"
            :room-id="roomId"
            @play="handlePlayFile"
            @close="showFiles = false"
          />

          <!-- Chat panel (unified with room messages; available pre-join) -->
          <div
            v-if="showChat"
            class="chat-panel d-flex flex-column"
          >
            <v-toolbar density="compact" flat>
              <v-toolbar-title class="text-body-1">
                {{ $t('call.chat') }}
              </v-toolbar-title>
              <v-spacer />
              <!-- Below 960 px the panel covers the video: this is the way back. -->
              <v-btn class="d-md-none" icon="mdi-close" size="small" aria-label="Close chat" @click="showChat = false" />
            </v-toolbar>
            <v-divider />

            <!-- Messages list using shared messageStore -->
            <div ref="chatListRef" class="flex-grow-1 overflow-y-auto pa-3">
              <div
                v-if="messageStore.messages.length === 0"
                class="text-center text-medium-emphasis mt-4"
              >
                {{ $t('call.noChatMessages') }}
              </div>
              <div
                v-for="msg in messageStore.messages"
                :key="msg.id"
                class="mb-2"
              >
                <MessageBubble
                  :message="msg"
                  :editable="msg.author_id === currentUserId"
                  compact
                  @reply="handleReplyInChat(msg)"
                  @react="(emoji) => handleReact(msg.id, emoji)"
                  @edit="(content) => handleEdit(msg.id, content)"
                  @delete="handleDelete(msg.id)"
                />
              </div>
            </div>

            <v-divider />

            <!-- Chat input using MessageEditor -->
            <div class="pa-2">
              <MessageEditor
                ref="chatEditorRef"
                :placeholder="$t('call.chatPlaceholder')"
                :members="roomMembers"
                :tenant-id="tenantId"
                :room-id="roomId"
                @send="handleSendChat"
              />
            </div>
          </div>
        </div>

        <!-- Controls bar -->
        <v-toolbar v-if="joined" density="compact" color="grey-darken-4">
          <v-spacer />
          <v-btn
            :icon="conferenceStore.isMuted ? 'mdi-microphone-off' : 'mdi-microphone'"
            :color="conferenceStore.isMuted ? 'error' : undefined"
            @click="conferenceStore.toggleMute()"
          />
          <v-btn
            :icon="conferenceStore.isVideoOn ? 'mdi-video' : 'mdi-video-off'"
            :color="!conferenceStore.isVideoOn ? 'error' : undefined"
            @click="conferenceStore.toggleVideo()"
          />
          <!-- Only where the browser can share a screen: phone browsers have
               no getDisplayMedia, and the button answered a tap with "Screen
               share failed: navigator.mediaDevices.getDisplayMedia is not a
               function". -->
          <v-btn
            v-if="canScreenShare"
            :icon="conferenceStore.isScreenSharing ? 'mdi-monitor-off' : 'mdi-monitor-share'"
            :color="conferenceStore.isScreenSharing ? 'success' : undefined"
            @click="handleScreenShare"
          />
          <v-btn
            v-if="pip.isSupported.value"
            icon="mdi-picture-in-picture-bottom-right"
            :color="pip.isPiPActive.value ? 'primary' : undefined"
            @click="togglePiP"
          />
          <v-btn icon="mdi-phone-hangup" color="error" @click="handleLeave" />
          <v-spacer />
        </v-toolbar>
      </div>
    </div>

    <!-- Confirmation dialog for switching calls -->
    <v-dialog v-model="showSwitchDialog" max-width="400">
      <v-card>
        <v-card-title class="text-h6">Already in a call</v-card-title>
        <v-card-text>
          You are already in a call in "{{ conferenceStore.roomName }}".
          <!-- #1637 — asked on this call's own page, before it shows another room's. -->
          <template v-if="switchTo !== null">
            Leave that call and join {{ switchTo ? `the call in "${switchTo}"` : 'the other call' }}?
          </template>
          <template v-else>Leave that call and join this one?</template>
        </v-card-text>
        <v-card-actions>
          <v-spacer />
          <v-btn variant="text" data-testid="call-switch-cancel" @click="showSwitchDialog = false">Cancel</v-btn>
          <v-btn color="primary" variant="tonal" data-testid="call-switch-confirm" @click="confirmSwitch">Switch Call</v-btn>
        </v-card-actions>
      </v-card>
    </v-dialog>
  </div>
</template>

<script setup lang="ts">
import { ref, computed, onMounted, onUnmounted, watch, nextTick, type Component } from 'vue'
import { storeToRefs } from 'pinia'
import { onBeforeRouteUpdate, useRoute, useRouter } from 'vue-router'
import { useDisplay } from 'vuetify'
import { handOffJoin, takeJoin } from '@/composables/callSwitch'
import { useAuthStore } from '@/stores/auth'
import { useRoomStore } from '@/stores/rooms'
import { useMessageStore } from '@/stores/messages'
import { useWsStore } from '@/stores/ws'
import { useConferenceStore, type RoomClosed } from '@/stores/conference'
import { useSnackbar } from '@/composables/useSnackbar'
import { onSessionEnded } from '@/api/session'
import { useAudioPlayback } from '@/composables/useAudioPlayback'
import { useConferenceLayout } from '@/composables/useConferenceLayout'
import { usePictureInPicture } from '@/composables/usePictureInPicture'
import { useBlackPictureTiles } from '@/composables/useBlackPictureTiles'
import type { TileVisibility } from '@/utils/viewReport'
import LayoutSwitcher from '@/components/conference/LayoutSwitcher.vue'
import ConferenceFilesPanel from '@/components/conference/ConferenceFilesPanel.vue'
import MessageBubble from '@/components/chat/MessageBubble.vue'
import MessageEditor, { type MentionData } from '@/components/chat/MessageEditor.vue'
import type { MentionItem } from '@/components/chat/MentionList.vue'
import TiledLayout from '@/components/conference/layouts/TiledLayout.vue'
import SpotlightLayout from '@/components/conference/layouts/SpotlightLayout.vue'
import SidebarLayout from '@/components/conference/layouts/SidebarLayout.vue'
import { shortId } from '@/utils/shortId'

const route = useRoute()
const router = useRouter()
const authStore = useAuthStore()
const roomStore = useRoomStore()
const messageStore = useMessageStore()
const wsStore = useWsStore()
const conferenceStore = useConferenceStore()
const {
  localStream,
  isMuted: isMutedRef,
  audioLevels: audioLevelsRef,
  activeSpeakerKey: activeSpeakerKeyRef,
} = storeToRefs(conferenceStore)
const pip = usePictureInPicture()
const audioPlayback = useAudioPlayback()
const snackbar = useSnackbar()

const audioInputs = computed(() =>
  conferenceStore.availableDevices
    .filter((d) => d.kind === 'audioinput')
    .map((d, i) => ({ label: d.label || 'Device ' + i, deviceId: d.deviceId }))
)
const videoInputs = computed(() =>
  conferenceStore.availableDevices
    .filter((d) => d.kind === 'videoinput')
    .map((d, i) => ({ label: d.label || 'Device ' + i, deviceId: d.deviceId }))
)

const tenantId = computed(() => route.params.tenantId as string)
const roomId = computed(() => route.params.roomId as string)
// #4395 — this page shows its room while it is mounted (it remounts by
// roomId), so the unread check does not count that room's messages here: the
// open chat panel reads them, the closed one shows its dot. Once the page is
// left (the mini view, another page) they count again.
const releaseShownRoom = roomStore.showRoom(roomId.value)
const joined = ref(false)
const joining = ref(false)
const showChat = ref(false)
const showFiles = ref(false)
// FR-116 — below 960 px the chat and files panels overlay the video, so the
// chat starts closed there (it opened on every join, covering the call) and
// only one panel is open at a time.
const { smAndDown } = useDisplay()
const canScreenShare = typeof navigator !== 'undefined' && !!navigator.mediaDevices?.getDisplayMedia
// A closed chat — the phone's default now — still says when someone wrote: a
// dot on its button. The WS handler never bumps the unread count of the room
// this page shows (#4395, `shownRoomId`), so arrivals are noticed here (once
// the first load is in, which is not news); the server's count covers what
// came before the page opened.
const chatUnseen = ref(false)
let chatPrimed = false
const chatDot = computed(
  () => !showChat.value && (chatUnseen.value || (roomStore.unreadCounts[roomId.value] ?? 0) > 0),
)
watch(showChat, async (open) => {
  if (!open) return
  chatUnseen.value = false
  if (smAndDown.value) showFiles.value = false
  // The panel is v-if'd: one opened after the page loaded rendered at its
  // top, the OLDEST message — the scroll on mount and join found no list.
  await nextTick()
  scrollChatToBottom()
})
const showSwitchDialog = ref(false)
/** #1637 — while the dialog asks about an in-place switch: the other room's
 *  name ('' when unknown). `null` when it asks for the Join button. */
const switchTo = ref<string | null>(null)
const chatEditorRef = ref<InstanceType<typeof MessageEditor> | null>(null)
const chatListRef = ref<HTMLElement | null>(null)
const roomMembers = ref<MentionItem[]>([])

const currentUserId = computed(() => authStore.user?.id)

async function fetchRoomMembers() {
  if (!tenantId.value || !roomId.value) return
  try {
    const members = await roomStore.fetchMembers(tenantId.value, roomId.value)
    roomMembers.value = members.map((m) => ({
      id: m.id,
      user_id: m.user_id,
      display_name: m.display_name,
      username: m.username,
    }))
  } catch {
    // members list not critical
  }
}

const localDisplayName = computed(() => authStore.user?.display_name ?? 'You')

function getDisplayName(userId: string): string {
  const participant = roomStore.participants.find((p) => p.user_id === userId)
  return participant?.display_name || shortId(userId)
}

const layoutCtrl = useConferenceLayout(
  localStream,
  conferenceStore.remoteStreams,
  isMutedRef,
  audioLevelsRef,
  activeSpeakerKeyRef,
  getDisplayName,
  localDisplayName,
  {
    video: conferenceStore.remoteVideoPaused,
    audio: conferenceStore.remoteAudioPaused,
    narrow: smAndDown,
  },
)

const layoutComponent = computed<Component>(() => {
  switch (layoutCtrl.layout.value.effectiveMode) {
    case 'spotlight': return SpotlightLayout
    case 'sidebar': return SidebarLayout
    default: return TiledLayout
  }
})

const layoutProps = computed(() => {
  const l = layoutCtrl.layout.value
  const selfP = layoutCtrl.selfParticipant.value
  const speakerKey = conferenceStore.activeSpeakerKey

  if (l.effectiveMode === 'tiled') {
    return {
      participants: l.primary,
      selfParticipant: l.selfViewFloating ? selfP : null,
      selfViewFloating: l.selfViewFloating,
      selfViewMode: layoutCtrl.prefs.value.selfViewMode,
      activeSpeakerKey: speakerKey,
    }
  }
  // spotlight or sidebar — `selfViewMode` used to be omitted here, which is
  // why "in grid (cropped/uncropped)" appeared dead: Auto resolves to one of
  // these two for screen shares and for any call of two people (FR-25).
  return {
    primary: l.primary,
    secondary: l.secondary,
    selfParticipant: l.selfViewFloating ? selfP : null,
    selfViewFloating: l.selfViewFloating,
    selfViewMode: layoutCtrl.prefs.value.selfViewMode,
    activeSpeakerKey: speakerKey,
  }
})

function handleTogglePin(streamKey: string) {
  layoutCtrl.togglePin(streamKey)
}

function handleSpotlight(streamKey: string) {
  layoutCtrl.toggleSpotlight(streamKey)
}

// FR-124 — your own camera's picture is black (a covered lens, a closed
// privacy shutter): the warning over the call says so. Only YOUR camera earns
// it, since you are the one who can uncover it; a peer's black picture is
// named on their tile.
const blackPictures = useBlackPictureTiles()
const localPictureBlack = computed(() => blackPictures.isBlack('local'))
const blackWarningClosed = ref(false)

function handlePictureBlack(streamKey: string, black: boolean) {
  blackPictures.report(streamKey, black)
}

// FR-127 P1 — receive what is visible: the tiles on screen, from the tiles
// themselves, go to the store, which tells the server which video to send.
// Off screen means the server pauses that video; audio always flows.
function handleTileVisible(streamKey: string, report: TileVisibility) {
  conferenceStore.reportTileVisible(streamKey, report)
}

// A warning closed by hand stays closed only for this black spell: once the
// picture shows something, the next black spell warns again.
watch(localPictureBlack, (black) => {
  if (!black) blackWarningClosed.value = false
})

/**
 * FR-25 — the tile lookup depends on `data-stream-key`, which no layout was
 * passing, so this silently found nothing and PiP looked broken. The layouts
 * bind it now; a miss here is worth saying out loud rather than swallowing.
 */
async function handlePiP(streamKey: string) {
  const videoEl = document.querySelector(
    `video[data-stream-key="${streamKey}"]`,
  ) as HTMLVideoElement | null
  if (!videoEl) {
    snackbar.showError('That video is not on screen right now')
    return
  }
  const failure = await pip.requestPiP(videoEl)
  if (failure) snackbar.showError(failure)
}

function togglePiP() {
  if (pip.isPiPActive.value) {
    pip.exitPiP()
    return
  }
  // Prefer the speaker, then any remote, then yourself — a solo call used
  // to fall off the end of this and do nothing at all.
  const speakerKey = conferenceStore.activeSpeakerKey
  const firstRemote = conferenceStore.remoteStreams.keys().next().value as string | undefined
  handlePiP(speakerKey || firstRemote || 'local')
}

const statusColor = computed(() => {
  switch (roomStore.current?.conference_status) {
    case 'in_progress': return 'success'
    case 'scheduled': return 'info'
    case 'ended': return 'grey'
    default: return 'warning'
  }
})

function formatTime(iso: string): string {
  const d = new Date(iso)
  return d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
}

function scrollChatToBottom() {
  if (chatListRef.value) {
    chatListRef.value.scrollTop = chatListRef.value.scrollHeight
  }
}

// Auto-scroll when new messages arrive
watch(
  () => messageStore.messages.length,
  async (n, o) => {
    // FR-116 — someone else wrote while the chat was closed: its dot.
    const last = messageStore.messages[n - 1]
    if (chatPrimed && !showChat.value && n > o && last && last.author_id !== currentUserId.value) {
      chatUnseen.value = true
    }
    await nextTick()
    scrollChatToBottom()
  },
)

async function handleSendChat(content: string, mentions?: MentionData, attachmentIds?: string[]) {
  if (!content && (!attachmentIds || attachmentIds.length === 0)) return
  try {
    await messageStore.sendMessage(tenantId.value, roomId.value, content, undefined, mentions, attachmentIds)
  } catch (err) {
    console.error('Failed to send chat message:', err)
  }
}

function handleReplyInChat(msg: { id: string; author_name: string; content: string }) {
  // Quote the message content as a reply
  const quote = msg.content.split('\n').map((l) => `> ${l}`).join('\n')
  const replyPrefix = `> **${msg.author_name}**:\n${quote}\n\n`
  chatEditorRef.value?.setContent(replyPrefix)
  chatEditorRef.value?.focus()
}

async function handleReact(messageId: string, emoji: string) {
  await messageStore.toggleReaction(tenantId.value, roomId.value, messageId, emoji)
}

async function handleEdit(messageId: string, content: string) {
  await messageStore.editMessage(tenantId.value, roomId.value, messageId, content)
}

async function handleDelete(messageId: string) {
  await messageStore.deleteMessage(tenantId.value, roomId.value, messageId)
}

async function confirmSwitch() {
  // #1637 — the dialog asked about an in-place switch: the guard below leaves.
  if (settleSwitch) {
    answerSwitch(true)
    showSwitchDialog.value = false
    return
  }
  showSwitchDialog.value = false
  // Leave the current call first: its media at once, whatever the server
  // answers, or the store would join it again by itself (#5410).
  const { tenantId: tid, roomId: rid } = conferenceStore
  joining.value = true // the button is this switch's until its join ends
  conferenceStore.leaveRoom('person')
  if (tid && rid) {
    try {
      if (!(await doneWithin(roomStore.leaveCall(tid, rid), LEAVE_WAIT_MS))) {
        console.warn('[call] leaving before a switch was not answered')
      }
    } catch (e) {
      console.warn('[call] leaving before a switch failed', e)
    }
  }
  if (pageGone) return
  // Now join the new call
  await doJoin()
}

async function handleJoin() {
  if (joined.value || joining.value) return

  // If already in a different call, show confirmation dialog
  if (conferenceStore.isInCall && conferenceStore.roomId !== roomId.value) {
    switchTo.value = null
    showSwitchDialog.value = true
    return
  }

  // If returning to the same call, just show the full UI
  if (conferenceStore.isInCall && conferenceStore.roomId === roomId.value) {
    joined.value = true
    showChat.value = !smAndDown.value
    window.addEventListener('beforeunload', warnBeforeLeave)
    conferenceStore.startActiveSpeaker()
    wsStore.onMediaMessage('media:audio_playback', audioPlayback.handlePlaybackMessage)
    conferenceStore.setRehomedWhenOff(handleMediaRoomClosed)
    void readParticipants(tenantId.value, roomId.value)
    await messageStore.fetchMessages(tenantId.value, roomId.value).catch(() => {})
    await nextTick()
    scrollChatToBottom()
    return
  }

  await doJoin()
}

// C-4 — the server folds a conference island when its pod loses the
// media-room claim (multi-pod rehome) and pushes media:room_closed with
// reason "rehomed": rejoin transparently — the fresh join lands on the
// surviving owner pod. Other reasons (call actually ended) keep today's
// behavior (room:call_ended drives the teardown).
//
// #5041 — the store holds the call, so it takes that message itself while in
// a call (`stores/conference.ts` `handleRoomClosed`), from this page and the
// mini view alike, and rejoins in its one rejoin: a pod roll can fold the
// room and end the socket at once, and one rejoin in flight is the only safe
// number. With '0' in `roomler-call-rejoin` it hands the message here, to
// the page's own rejoin below, which is master's.
let rehomeRejoining = false
async function handleMediaRoomClosed(data: RoomClosed) {
  if (data.reason !== 'rehomed' || data.room_id !== roomId.value) return
  if (rehomeRejoining || !joined.value) return
  rehomeRejoining = true
  try {
    conferenceStore.leaveRoom()
    joined.value = false
    await doJoin()
  } finally {
    rehomeRejoining = false
  }
}

// #5070 — heard from the page's start: its load, and the leave a switch makes,
// wait too, and a session that ends meanwhile takes the join after them along.
let pageSessionEnded = false
onUnmounted(
  onSessionEnded(() => {
    pageSessionEnded = true
  }),
)

// #5274 — the list of participants gives the tiles their names. It is no reason
// to fail a join, nor to throw a person out of a running call: a failed read is
// asked again, and until it lands a tile shows a short id. Nothing else reads
// the list during a call.
const PARTICIPANTS_AGAIN_MS = [2_000, 5_000, 15_000]
let pageGone = false
async function readParticipants(tid: string, rid: string) {
  for (const again of [...PARTICIPANTS_AGAIN_MS, null]) {
    try {
      await roomStore.fetchParticipants(tid, rid)
      return
    } catch (e) {
      console.warn('[call] reading the participants failed', e)
    }
    if (again === null) return
    await new Promise((r) => setTimeout(r, again))
    if (pageGone || !joined.value || conferenceStore.roomId !== rid) return
  }
}

/** The camera or the microphone was refused, or there is none, at this page's
 *  last join: the next click joins without them, to listen. */
let devicesRefused = false

async function doJoin() {
  if (pageSessionEnded) return
  joining.value = true
  // The join is for the room it began in: the URL may name another by its end.
  const tid = tenantId.value
  const rid = roomId.value
  const anotherCallPage = () => route.name === 'room-call' && roomId.value !== rid
  const join = conferenceStore.beginJoin(rid)
  // #5070 — the join belongs to the session that began it. Each step waits, the
  // first on the page's socket, and one that ends in another session's time
  // must not be followed by the next.
  let sessionEnded = false
  const stopListening = onSessionEnded(() => {
    sessionEnded = true
  })
  const step = async <T,>(work: Promise<T>): Promise<T> => {
    const done = await work
    if (sessionEnded) throw new Error('signed out')
    if (join.replaced()) throw new Error('joined again')
    // #5274 — the person opened another room's call page meanwhile, which
    // would not show this call.
    if (anotherCallPage()) throw new Error('another call was opened')
    return done
  }
  let memberAsked = false
  try {
    // #3416 — the join waits for the page's socket to have its id, and is
    // refused without one. Waiting before the start too means a refused join
    // leaves no call started with nobody in it.
    await step(roomStore.callConnectionId())
    await step(roomStore.startCall(tid, rid))
    memberAsked = true
    await step(roomStore.joinCall(tid, rid))
    await step(roomStore.fetchRoom(tid, rid))

    // Use conference store instead of composable
    const rName = roomStore.current?.name || 'Call'
    await step(conferenceStore.joinRoom(tid, rid, rName))
    try {
      await step(conferenceStore.produceLocalMedia())
      devicesRefused = false
    } catch (err) {
      // In the call with no stream: the browser gave no camera or microphone.
      // The first click says why and leaves; the second one joins to listen.
      const refused = !sessionEnded && conferenceStore.isInCall && !conferenceStore.localStream
      const listen = refused && devicesRefused && !anotherCallPage()
      devicesRefused = refused
      if (!listen) throw err
      console.warn('[call] joined without a camera or microphone', err)
    }

    // #5274 — the media runs, so from here to the open call nothing waits, and
    // nothing fails it: a call without a speaker's frame is still the call.
    try {
      conferenceStore.startActiveSpeaker()
    } catch (e) {
      console.warn('[call] no active speaker', e)
    }
    wsStore.onMediaMessage('media:audio_playback', audioPlayback.handlePlaybackMessage)
    if (!pageGone) conferenceStore.setRehomedWhenOff(handleMediaRoomClosed) // else nothing takes it back
    joined.value = true
    showChat.value = !smAndDown.value
    if (!pageGone) window.addEventListener('beforeunload', warnBeforeLeave)
  } catch (err: unknown) {
    // The login page needs no word about a call nobody there was joining, and
    // the store has left the call by itself.
    if (sessionEnded) return
    // A newer join has the page, and says what there is to say. Where the
    // person is not in this room by it, this one's place in it ends below.
    if (join.replaced() && conferenceStore.holdsRoom(rid)) return
    // Nor is there a word to add when the person left the call themselves, or
    // when the store's rejoin failed: it left the call and said why (#5280).
    const said = (err as { said?: boolean }).said === true
    const say = () => {
      if (!sessionEnded && !said && !join.replaced() && !anotherCallPage()) sayJoinFailed(err as Error)
    }
    await leaveFailedJoin(tid, rid, memberAsked, say, () => sessionEnded)
    return
  } finally {
    stopListening()
    join.end()
    joining.value = false
  }

  void readParticipants(tid, rid)
  if (pageGone) return
  fetchRoomMembers()
  await messageStore.fetchMessages(tid, rid).catch(() => {})
  // Scroll chat to latest message after joining
  await nextTick()
  scrollChatToBottom()
}

function sayJoinFailed(error: Error) {
  if (error.name === 'NotAllowedError') {
    snackbar.showError('Camera/microphone access denied. Please allow permissions in your browser settings.')
  } else if (error.name === 'NotFoundError') {
    snackbar.showError('No camera or microphone found. Please connect a device and try again.')
  } else {
    snackbar.showError('Failed to join call: ' + error.message)
  }
}

/** How long the Join button waits for a leave of this page, and a switch for the other call's. */
const LEAVE_WAIT_MS = 5_000

/** Whether `work` is done within `ms`. Its own failure is thrown. */
async function doneWithin(work: Promise<unknown>, ms: number): Promise<boolean> {
  let timer: ReturnType<typeof setTimeout> | undefined
  const late = new Promise<false>((resolve) => {
    timer = setTimeout(() => resolve(false), ms)
  })
  try {
    return await Promise.race([work.then(() => true), late])
  } finally {
    clearTimeout(timer)
  }
}

/**
 * #5274 — a join that failed leaves the call: the camera and the microphone
 * stop first, then the page says why (`say`), then the server is told. Neither
 * half may throw over the join's own error, or hide what it says.
 */
async function leaveFailedJoin(
  tid: string,
  rid: string,
  memberAsked: boolean,
  say: () => void,
  sessionEnded: () => boolean,
) {
  try {
    // Never another room's call, which the store may hold by now.
    if (conferenceStore.roomId === rid) conferenceStore.leaveRoom()
  } catch (e) {
    console.warn('[call] closing the media of a failed join failed', e)
  }
  say()
  if (!memberAsked) return
  // The leave can meet what the join met (a 429): it is asked once more. The
  // Join button waits for it, or a late leave would end the next join. A leave
  // names the page's connection; one that named none would end the person's
  // calls on other devices too, and a lost socket's part the server ends itself.
  for (const again of [2_000, null]) {
    if (sessionEnded() || !wsStore.connectionId) return
    try {
      if (await doneWithin(roomStore.leaveCall(tid, rid), LEAVE_WAIT_MS)) return
      // #5302 — no answer, and it may still arrive. It names this page's
      // connection, so the page takes a new one: the server ends the old one's
      // part of the call at its close, and the next join waits for the new id,
      // which the late leave does not name. Only from this page: a person who
      // went on to another one can be joining another call on this socket, or
      // be in a remote-control session that is signalled over it.
      if (sessionEnded() || pageGone) return
      console.warn('[call] leaving after a failed join was not answered: the page takes a new socket')
      wsStore.forceRedial()
      return
    } catch (e) {
      console.warn('[call] leaving after a failed join failed', e)
      // The API client shows some refusals by itself, over the join's words.
      say()
    }
    if (again === null) return
    await new Promise((r) => setTimeout(r, again))
    // Joined again from a page opened since: that membership is not this one.
    if (conferenceStore.roomId === rid) return
  }
}

/**
 * This page's call, ended: the media, the handlers and the server's membership.
 * #5440 — it is off the page at once, whatever the server answers. Whether the
 * server took the leave.
 */
async function leaveThisCall(): Promise<boolean> {
  const [tid, rid] = [tenantId.value, roomId.value]
  // Remove beforeunload warning
  window.removeEventListener('beforeunload', warnBeforeLeave)

  // Stop active speaker (store-managed)
  conferenceStore.stopActiveSpeaker()

  // Leave via conference store (tears down mediasoup), before anything waits
  conferenceStore.leaveRoom('person')
  joined.value = false
  showChat.value = false
  showFiles.value = false

  // Exit PiP if active
  if (pip.isPiPActive.value) {
    await pip.exitPiP()
  }

  // Clean up audio playback
  audioPlayback.stopCurrentPlayback()
  wsStore.offMediaMessage('media:audio_playback')
  conferenceStore.clearRehomedWhenOff(handleMediaRoomClosed)

  roomStore.clearRoomFiles()
  // As after a join that failed: the Join button waits for the leave, and one
  // that could name no connection is not sent.
  if (!wsStore.connectionId) return false
  joining.value = true
  try {
    if (await doneWithin(roomStore.leaveCall(tid, rid), LEAVE_WAIT_MS)) return true
    console.warn('[call] the leave was not answered: the page takes a new socket')
  } catch (e) {
    console.warn('[call] the leave failed: the page takes a new socket', e)
  } finally {
    joining.value = false
  }
  // The server ends the old socket's part of the call at its close, as a closed
  // tab's, and a leave that still arrives does not name the next join's.
  if (!pageGone && !pageSessionEnded) wsStore.forceRedial()
  return false
}

async function handleLeave() {
  const home = `/tenant/${tenantId.value}`
  // #5440 — with the server out of reach the person stays at "Ready to join?":
  // the next page's code may not load, which ends at the browser's error page.
  if ((await leaveThisCall()) && !pageGone) router.push(home)
}

// #1637 — the app bar's Active Calls menu, and the "Call started in …"
// snackbar, push another room's call onto this page in place. The route
// remounts the page by roomId, so the other room gets a page of its own. The
// call this page is in is this page's to settle, and it asks what the Join
// button asks: Switch leaves this call, and the next page joins the other
// (`handOffJoin`); Cancel keeps the call and the URL where they are.
let settleSwitch: ((go: boolean) => void) | null = null
function answerSwitch(go: boolean) {
  const settle = settleSwitch
  settleSwitch = null
  settle?.(go)
}
// Cancel, Escape and a click outside all close the dialog: each one stays.
watch(showSwitchDialog, (open) => {
  if (!open) answerSwitch(false)
})
onBeforeRouteUpdate(async (to) => {
  const next = to.name === 'room-call' ? String(to.params.roomId ?? '') : ''
  if (!next || next === roomId.value) return true
  const inThisCall = joined.value && conferenceStore.isInCall && conferenceStore.roomId === roomId.value
  if (!inThisCall) return true
  // A second switch while the first is asked replaces it.
  answerSwitch(false)
  const go = await new Promise<boolean>((resolve) => {
    settleSwitch = resolve
    switchTo.value = roomStore.rooms.find((r) => r.id === next)?.name ?? ''
    showSwitchDialog.value = true
  })
  if (!go) return false
  try {
    await leaveThisCall()
  } catch (e) {
    // Closing the media failed, and the switch was asked for.
    console.warn('[call] leaving before a switch failed', e)
  }
  handOffJoin(next)
  return true
})

function toggleFiles() {
  showFiles.value = !showFiles.value
  // One overlay at a time below 960 px (FR-116).
  if (showFiles.value && smAndDown.value) showChat.value = false
  if (showFiles.value) {
    roomStore.fetchRoomFiles(tenantId.value, roomId.value)
  }
}

function handlePlayFile(file: { id: string; url: string; filename: string }) {
  wsStore.send('media:play_audio', {
    room_id: roomId.value,
    file_id: file.id,
  })
}

async function handleScreenShare() {
  if (conferenceStore.isScreenSharing) {
    conferenceStore.stopScreenShare()
  } else {
    try {
      await conferenceStore.startScreenShare()
    } catch (err: unknown) {
      const error = err as Error
      if (error.name === 'AbortError' || error.name === 'NotAllowedError') {
        // User cancelled the screen share picker — do nothing
      } else {
        snackbar.showError('Screen share failed: ' + error.message)
      }
    }
  }
}

const warnBeforeLeave = (e: BeforeUnloadEvent) => {
  e.preventDefault()
}

// Auto-mark room messages read while the chat panel is visible. The call
// view has no scroll-observer like ChatView — an open panel means the user
// is reading; debounced so a burst of incoming messages is one API call.
// (Messages read here used to stay unread forever and produce stuck badges.)
let readAllTimer: ReturnType<typeof setTimeout> | null = null
function scheduleMarkAllRead() {
  if (!showChat.value) return
  if (readAllTimer) clearTimeout(readAllTimer)
  readAllTimer = setTimeout(() => {
    roomStore.markAllRead(tenantId.value, roomId.value)
  }, 1200)
}
watch(showChat, (open) => {
  if (open) scheduleMarkAllRead()
})
watch(
  () => messageStore.messages.length,
  () => scheduleMarkAllRead(),
)

onMounted(async () => {
  // #1637 — taken first, so a hand-off is spent by this mount whatever follows.
  const joinOnArrival = takeJoin(roomId.value)
  // Enumerate devices for pre-join selection
  conferenceStore.enumerateDevices()

  try {
    await roomStore.fetchRoom(tenantId.value, roomId.value)
  } catch {
    // Room not found
  }

  // Room chat is available pre-join too: a refreshed /call page used to
  // render no chat (and fetch none) until the user re-joined the call.
  showChat.value = !smAndDown.value
  fetchRoomMembers()
  await messageStore.fetchMessages(tenantId.value, roomId.value).catch(() => {})
  await nextTick()
  scrollChatToBottom()
  // From here a new message is news (the closed chat's dot, FR-116).
  chatPrimed = true

  // If already in call for this room (returned from mini-view), restore full view
  if (conferenceStore.isInCall && conferenceStore.roomId === roomId.value) {
    joined.value = true
    window.addEventListener('beforeunload', warnBeforeLeave)
    conferenceStore.startActiveSpeaker()
    wsStore.onMediaMessage('media:audio_playback', audioPlayback.handlePlaybackMessage)
    conferenceStore.setRehomedWhenOff(handleMediaRoomClosed)
    void readParticipants(tenantId.value, roomId.value)
  } else if (joinOnArrival && !conferenceStore.isInCall) {
    // The previous room's page left its call for this one (Switch Call).
    await doJoin()
  }
})

onUnmounted(() => {
  pageGone = true
  releaseShownRoom()
  conferenceStore.clearRehomedWhenOff(handleMediaRoomClosed)
  window.removeEventListener('beforeunload', warnBeforeLeave)
  if (readAllTimer) clearTimeout(readAllTimer)
})
</script>

<style scoped>
.conference-root {
  display: flex;
  flex-direction: column;
  flex: 1 1 0;
  min-height: 0;
  overflow: hidden;
}
.conference-row {
  display: flex;
  flex: 1 1 0;
  min-height: 0;
  overflow: hidden;
}
.conference-main-col {
  display: flex;
  flex-direction: column;
  flex: 1 1 0;
  min-height: 0;
  min-width: 0;
  overflow: hidden;
}
.chat-panel {
  width: 320px;
  min-width: 280px;
  min-height: 0;
  border-left: 1px solid rgba(var(--v-border-color), var(--v-border-opacity));
  background: rgb(var(--v-theme-surface));
}
/* A 320 px column beside the video squeezed it to nothing on a phone (and
   pushed the chat's own editor off the edge): below 960 px it overlays the
   call's content area instead. */
@media (max-width: 959.98px) {
  .chat-panel {
    position: absolute;
    top: 0;
    right: 0;
    bottom: 0;
    width: 100%;
    min-width: 0;
    z-index: 5;
    border-left: 0;
  }
}
/* FR-124 — over the top of the call, clear of the controls bar, never wider
   than the stage on a phone. Under the chat overlay (z 5) when that is open. */
.media-link-notice {
  position: absolute;
  bottom: 8px;
  left: 50%;
  transform: translateX(-50%);
  width: max-content;
  max-width: min(560px, calc(100% - 16px));
  z-index: 4;
}
.black-picture-warning {
  position: absolute;
  top: 8px;
  left: 50%;
  transform: translateX(-50%);
  width: max-content;
  max-width: min(560px, calc(100% - 16px));
  z-index: 4;
}
</style>
