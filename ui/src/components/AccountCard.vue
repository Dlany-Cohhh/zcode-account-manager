<script setup>
import { ref, computed } from 'vue'
import { ArrowRightLeft, Download, Trash2, Pencil, Check, X, AlertTriangle, Chrome } from 'lucide-vue-next'
import QuotaBar from './QuotaBar.vue'
import StatusPill from './StatusPill.vue'
import { useAppStore } from '../store'
import { formatShortDateTime, formatUnits, t } from '../i18n'

const props = defineProps({ account: { type: Object, required: true }, current: Boolean })
const store = useAppStore()
const editing = ref(false)
const draftName = ref(props.account.name)
// 快照里 remaining 是绝对额度（可能上亿），只能配合 total 换算成百分比
const remainingPct = computed(() => {
  const q = props.account.quota
  if (!q || q.isEmpty) return null
  if (typeof q.remaining === 'number' && typeof q.total === 'number' && q.total > 0) return (q.remaining / q.total) * 100
  if (typeof q.percentUsed === 'number') return 100 - q.percentUsed
  return null
})
const sessionHealth = computed(() => props.account.sessionHealth || null)
const sessionBad = computed(() => sessionHealth.value?.status === 'expired' || sessionHealth.value?.status === 'invalid')
const sessionExpiring = computed(() => sessionHealth.value?.status === 'expiring')
const sessionNotice = computed(() => {
  const h = sessionHealth.value
  if (!h) return ''
  if (h.status === 'expired') {
    return h.expiresAt
      ? t('card.sessionExpiredAt', { time: formatShortDateTime(h.expiresAt) })
      : t('card.sessionExpired')
  }
  if (h.status === 'invalid') return t('card.sessionInvalid')
  if (h.status === 'expiring' && h.expiresAt) {
    return t('card.sessionExpiringAt', { time: formatShortDateTime(h.expiresAt) })
  }
  return ''
})
const status = computed(() => {
  const hs = sessionHealth.value?.status
  if (hs === 'expired' || hs === 'invalid' || hs === 'expiring') return hs
  if (remainingPct.value != null && remainingPct.value <= 0) return 'exhausted'
  return props.account.tokenStatus || 'active'
})
const fmt = (n) => n == null ? t('common.dash') : formatUnits(n)
const items = computed(() => props.account.quota?.items || [])
const showItems = computed(() => items.value.length > 1 || items.value.some((item) => item.expiresAt))
const exportOne = () => store.exportBackup([props.account.id], props.account.name)
const relogin = () => store.loginBrowserAdd()

async function rename() {
  const name = draftName.value.trim()
  if (!name) return
  const r = await store.run('account_rename', { id: props.account.id, name }, t('act.rename'))
  if (r) { await store.loadOverview(); editing.value = false }
}
async function switchAccount() { await store.switchAccount(props.account, 'hot') }
async function remove() {
  const ok = await store.ask({ title: t('dialog.deleteTitle', { name: props.account.name }), body: t('dialog.deleteBody'), danger: true, confirmText: t('dialog.deleteConfirm') })
  if (!ok) return
  const r = await store.run('account_remove', { id: props.account.id }, t('act.deleteAccount'))
  if (r !== null) { store.toast('ok', t('toast.deleted'), ''); await store.loadOverview() }
}
</script>

<template>
  <article class="card acc" :class="{ current, expired: sessionBad }">
    <div class="head">
      <div style="min-width:0">
        <div class="name">
          <template v-if="editing">
            <input class="input" v-model="draftName" style="height:26px;width:150px" @keydown.enter="rename" @keydown.esc="editing=false" />
            <button class="iconbtn" @click="rename"><Check :size="13" /></button>
            <button class="iconbtn" @click="editing=false"><X :size="13" /></button>
          </template>
          <template v-else>{{ account.name }}</template>
          <span v-if="current" class="chip warn">{{ t('card.current') }}</span>
          <span v-if="account.source === 'login'" class="chip">{{ t('card.loginCapture') }}</span>
        </div>
        <div class="email small muted">{{ account.email || account.userId || t('card.noEmail') }}</div>
      </div>
      <StatusPill :status="status" />
    </div>

    <QuotaBar :ratio="remainingPct" />
    <div class="row small muted num" style="justify-content:space-between">
      <span>{{ remainingPct == null ? t('common.dash') : t('card.remaining', { pct: remainingPct.toFixed(0) }) }}</span>
      <span>{{ t('card.todayUsed', { n: fmt(account.todayUsed) }) }}</span>
    </div>

    <div v-if="showItems" class="quota-items">
      <div v-for="item in items" :key="item.entitlementId || item.name" class="item-line small">
        <span class="muted">{{ item.name }}</span>
        <span class="spacer"></span>
        <span class="num">{{ fmt(item.used) }} / {{ fmt(item.total) }}</span>
        <span v-if="item.expiresAt" class="num muted">{{ t('common.validUntil', { time: formatShortDateTime(item.expiresAt) }) }}</span>
      </div>
    </div>

    <div v-if="sessionNotice" class="session-alert" :class="{ warn: sessionExpiring }" :title="sessionHealth?.reason || ''">
      <AlertTriangle :size="13" style="flex:none" />
      <span style="flex:1;min-width:0">{{ sessionNotice }}</span>
      <button v-if="sessionBad" class="btn sm danger" :disabled="store.busy.login_browser_add" @click="relogin">
        <Chrome :size="12" />{{ t('card.relogin') }}
      </button>
    </div>

    <div class="ops">
      <button class="btn sm primary" :disabled="current || store.busy.account_switch" @click="switchAccount">
        <ArrowRightLeft :size="12" />{{ t('card.switch') }}
      </button>
      <button class="btn sm" @click="editing = true; draftName = account.name"><Pencil :size="12" />{{ t('card.rename') }}</button>
      <span class="spacer"></span>
      <button class="iconbtn" :title="t('card.exportTitle')" :disabled="store.busy.backup_pick_path || store.busy.backup_export" @click="exportOne"><Download :size="14" /></button>
      <button class="iconbtn bad" :title="t('card.deleteTitle')" @click="remove"><Trash2 :size="14" /></button>
    </div>
  </article>
</template>
