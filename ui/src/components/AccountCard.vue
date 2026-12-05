<script setup>
import { ref, computed } from 'vue'
import { ArrowRightLeft, CloudUpload, Download, Trash2, Pencil, Check, X } from 'lucide-vue-next'
import QuotaBar from './QuotaBar.vue'
import StatusPill from './StatusPill.vue'
import { useAppStore } from '../store'
import { formatShortDateTime, formatTime, formatUnits, t } from '../i18n'

const props = defineProps({ account: { type: Object, required: true }, current: Boolean })
const store = useAppStore()
const editing = ref(false)
const draftName = ref(props.account.name)
// 快照里 remaining 是**绝对额度**（可能上亿），只能配合 total 换算成百分比
const remainingPct = computed(() => {
  const q = props.account.quota
  if (!q || q.isEmpty) return null
  if (typeof q.remaining === 'number' && typeof q.total === 'number' && q.total > 0) return (q.remaining / q.total) * 100
  if (typeof q.percentUsed === 'number') return 100 - q.percentUsed
  return null
})
const status = computed(() => props.account.tokenStatus || (remainingPct.value != null && remainingPct.value <= 0 ? 'exhausted' : 'active'))
const fmt = (n) => n == null ? t('common.dash') : formatUnits(n)
// 多套餐分组：每个额度项各自的用量与到期时间。只有一个套餐项又没有到期时间时不占地方
const items = computed(() => props.account.quota?.items || [])
const showItems = computed(() => items.value.length > 1 || items.value.some((item) => item.expiresAt))
/// 导出这一个账号：系统「另存为」→ 输出口令 → 写文件
const exportOne = () => store.exportBackup([props.account.id], props.account.name)
// 当前账号的网关同步状态来自 gateway:synced 事件（重启后为 null，视为未同步）
const gatewaySynced = computed(() => store.gatewaySync?.accountId === props.account.id)

async function rename() {
  const name = draftName.value.trim()
  if (!name) return
  const r = await store.run('account_rename', { id: props.account.id, name }, t('act.rename'))
  if (r) { await store.loadOverview(); editing.value = false }
}
async function switchAccount() { await store.switchAccount(props.account, 'hot') }
async function pushGateway() {
  const ok = await store.ask({ title: t('dialog.pushTitle'), body: t('dialog.pushBody'), confirmText: t('dialog.pushConfirm') })
  if (!ok) return
  const r = await store.run('gateway_import_local', {}, t('act.pushGateway'))
  if (r) { store.toast('ok', t('toast.pushed'), t('toast.pushedBody', { n: r.imported ?? 1 })); await store.loadGatewayAccounts() }
}
async function remove() {
  const ok = await store.ask({ title: t('dialog.deleteTitle', { name: props.account.name }), body: t('dialog.deleteBody'), danger: true, confirmText: t('dialog.deleteConfirm') })
  if (!ok) return
  const r = await store.run('account_remove', { id: props.account.id }, t('act.deleteAccount'))
  if (r !== null) { store.toast('ok', t('toast.deleted'), ''); await store.loadOverview() }
}
</script>

<template>
  <article class="card acc" :class="{ current }">
    <div class="head">
      <div style="min-width:0">
        <div class="name">
          <template v-if="editing">
            <input class="input" v-model="draftName" style="height:24px;width:150px" @keydown.enter="rename" @keydown.esc="editing=false" />
            <button class="iconbtn" @click="rename"><Check :size="13" /></button>
            <button class="iconbtn" @click="editing=false"><X :size="13" /></button>
          </template>
          <template v-else>{{ account.name }}</template>
          <span class="chip snap">{{ t('card.snapshot') }}</span>
          <span v-if="account.source === 'login'" class="chip">{{ t('card.loginCapture') }}</span>
          <span v-if="account.source === 'gateway'" class="chip">{{ t('card.fromGateway') }}</span>
          <span v-if="current" class="chip warn">{{ t('card.current') }}</span>
        </div>
        <div class="email small muted">{{ account.email || account.userId || t('card.noEmail') }}</div>
        <div v-if="current" class="tiny muted num">
          {{ gatewaySynced ? t('gw.syncedAt', { time: formatTime(store.gatewaySync.at) }) : t('gw.notSynced') }}
        </div>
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

    <div class="ops">
      <button class="btn sm primary" :disabled="current || store.busy.account_switch"
        :title="account.source === 'gateway' ? t('card.gatewaySource') : ''" @click="switchAccount">
        <ArrowRightLeft :size="12" />{{ t('card.switch') }}
      </button>
      <button class="btn sm" @click="editing = true; draftName = account.name"><Pencil :size="12" />{{ t('card.rename') }}</button>
      <span class="spacer"></span>
      <!-- 推送的是「本机当前登录态」而不是这张卡片上的账号，所以只在当前账号的卡片上给这个入口 -->
      <button v-if="current" class="iconbtn" :title="t('card.pushTitle')" @click="pushGateway"><CloudUpload :size="14" /></button>
      <button class="iconbtn" :title="t('card.exportTitle')" :disabled="store.busy.backup_pick_path || store.busy.backup_export" @click="exportOne"><Download :size="14" /></button>
      <button class="iconbtn bad" :title="t('card.deleteTitle')" @click="remove"><Trash2 :size="14" /></button>
    </div>
  </article>
</template>
