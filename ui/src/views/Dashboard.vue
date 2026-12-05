<script setup>
import { computed } from 'vue'
import { RefreshCw, Clock3, ArrowRight, Gift } from 'lucide-vue-next'
import { useRouter } from 'vue-router'
import RingGauge from '../components/RingGauge.vue'
import { useAppStore } from '../store'
import { formatShortDateTime, formatTime, formatUnits, t } from '../i18n'
const store = useAppStore()
const router = useRouter()
const current = computed(() => store.current)
const quota = computed(() => current.value?.quota)
const ratio = computed(() => {
  const q = quota.value
  if (!q || q.isEmpty) return null
  if (typeof q.remaining === 'number' && typeof q.total === 'number' && q.total > 0) return (q.remaining / q.total) * 100
  if (typeof q.percentUsed === 'number') return 100 - q.percentUsed
  return null
})
const fmt = (n) => n == null ? t('common.dash') : formatUnits(n)
// 「上次」：额度来自 billing 接口时没有日志观测时间，用账号快照的刷新时间；客户端日志兜底时才是观测时间
const statusTime = computed(() => {
  const at = current.value?.quotaRefreshedAt || quota.value?.usageObservedAt
  return at ? formatTime(at) : t('common.dash')
})
// 预测是后端的结构体 { days, avgDailyUsed, sampledDays }（只算本账号已结束的天的日均）。
// 当天还没过完、或这个账号没有完整天的用量时后端给 null：如实说「还没攒够」，不编数字。
const predictText = computed(() => {
  const prediction = store.prediction
  const days = Number(prediction?.days)
  return Number.isFinite(days)
    ? t('dash.predict', { days: days.toFixed(1), n: prediction.sampledDays })
    : t('dash.predictPending')
})
function itemRatio(item) {
  if (item?.total > 0 && typeof item.remaining === 'number') return (item.remaining / item.total) * 100
  return item?.percentUsed != null ? 100 - item.percentUsed : null
}
/// 账号剩余百分比：remaining 是绝对额度，缺 total 时退回 percentUsed，都没有则为 null（不编 0）
function accountPct(a) {
  const q = a?.quota
  if (!q || q.isEmpty) return null
  if (typeof q.remaining === 'number' && typeof q.total === 'number' && q.total > 0) return (q.remaining / q.total) * 100
  if (typeof q.percentUsed === 'number') return 100 - q.percentUsed
  return null
}
// 活动：生效时间只认 effectiveAt（0 = 立即生效，null = 上游未下发，不猜）
const claims = computed(() => store.claim?.plans || [])
const grantLines = (plan) => (plan.grants || []).map((g) =>
  t('claim.grant', { name: g.name, units: formatUnits(g.units), period: t(`period.${g.period || 'once'}`) })
)
const effectiveText = (at) =>
  at == null ? t('claim.effectiveUnknown') : at === 0 ? t('claim.effectiveNow') : t('claim.effectiveAt', { time: formatTime(at, true) })

// 领取：可领列表来自双通道合并；已生效/历史用于解释「为什么这里没有活动」
const claimBusy = computed(() => !!store.busy.claim_refresh || !!store.busy.claim_start)
const claimError = computed(() => store.claim?.error || null)
// 冷却是正常状态而不是故障：后端结构化返回剩余秒数，这里按当前语言渲染
const cooling = computed(() => {
  const state = store.claim?.cooling
  if (!state?.active) return ''
  return t('claim.cooling', { mins: Math.max(1, Math.ceil((state.remainingSecs || 0) / 60)) })
})
const activePlans = computed(() => store.claimCurrent?.plans || [])
// 其它账号上探测 / 刷新发现的活动：当前账号的已在上面的可领列表里，这里不重复
const probed = computed(() => store.activities.filter((item) => item.accountId !== current.value?.id))
const claimProbed = (item) => store.startClaim(item.plan, { id: item.accountId, name: item.accountName })
const claimHistory = computed(() => (store.claimCurrent?.history || []).slice(-3).reverse())
const campaignOf = (plan) => plan?.campaign?.title || plan?.campaign?.body || ''
function refreshClaim() {
  store.loadClaim(null, true)
  store.loadClaimCurrent()
}
function startClaim(plan) {
  store.startClaim(plan, current.value)
}
</script>

<template>
  <div>
    <div class="statusbar">
      <span class="row" style="gap:6px"><i class="dot" :class="store.gateway?.running ? 'on' : ''"></i>
        {{ store.gateway?.running ? t('dash.gatewayOn', { port: store.gateway.gatewayPort }) : t('dash.gatewayOff') }}</span>
      <span class="num">{{ current?.name || store.overview?.fingerprint?.name || store.overview?.fingerprint?.email || t('titlebar.noAccount') }}</span>
      <span class="spacer"></span>
      <button class="btn sm" :disabled="store.busy.quota_refresh" @click="store.refreshQuota"><RefreshCw :size="12" />{{ t('dash.refresh') }}</button>
      <span class="small muted num">{{ t('dash.lastUpdated', { time: statusTime }) }}</span>
    </div>

    <div v-if="current" class="grid g23">
      <div class="card">
        <div class="ring-wrap">
          <RingGauge :ratio="ratio" />
          <div style="flex:1;min-width:0;display:grid;gap:8px">
            <div v-for="item in quota?.items || []" :key="item.entitlementId || item.name" class="model-card">
              <div class="small muted">{{ item.name }}</div>
              <div class="bar"><i :style="{ width: (itemRatio(item) ?? 0) + '%', background: (itemRatio(item) ?? 100) < 20 ? 'var(--danger)' : (itemRatio(item) ?? 100) < 50 ? 'var(--accent)' : 'var(--success)' }"></i></div>
              <div class="num tiny muted row" style="justify-content:space-between;gap:8px">
                <span>{{ t('dash.usedRatio', { used: fmt(item.used), total: fmt(item.total) }) }}</span>
                <span v-if="item.expiresAt">{{ t('common.validUntil', { time: formatShortDateTime(item.expiresAt) }) }}</span>
              </div>
            </div>
            <div v-if="!quota?.items?.length" class="small muted">{{ t('dash.noQuota') }}</div>
            <span v-if="quota?.items?.length" class="chip warn" style="justify-self:start"><Clock3 :size="12" />{{ predictText }}</span>
          </div>
        </div>
      </div>
      <div class="card grid" style="align-content:start;gap:10px">
        <div class="stat"><div class="k">{{ t('stat.todayUsed') }}</div><div class="v num">{{ fmt(store.summary.today) }}</div></div>
        <div class="stat"><div class="k">{{ t('stat.allRemaining') }}</div><div class="v num">{{ fmt(store.summary.allRemaining) }}</div></div>
        <div class="stat"><div class="k">{{ t('stat.lowAccounts') }}</div><div class="v num" :class="store.summary.lowCount ? 'danger-text' : ''">{{ store.summary.lowCount ?? 0 }}</div></div>
        <div class="stat"><div class="k">{{ t('stat.snapshots') }}</div><div class="v num">{{ store.accounts.length }}</div></div>
      </div>
    </div>
    <div v-else class="card empty">
      <div class="small">{{ t('empty.noAccounts') }}</div>
      <button class="btn primary" @click="router.push('/accounts')">{{ t('empty.addFirst') }}</button>
    </div>

    <div class="section-label row" style="gap:8px">
      <span>{{ t('claim.title') }}</span>
      <span class="spacer"></span>
      <button class="btn sm" :disabled="claimBusy" @click="refreshClaim"><RefreshCw :size="12" />{{ t('claim.refresh') }}</button>
    </div>
    <div v-if="claimError" class="card empty">
      <div class="small">{{ claimError }}</div>
      <div class="tiny muted">{{ t('claim.emptyBody') }}</div>
    </div>
    <div v-else-if="cooling" class="card empty">
      <div class="small">{{ cooling }}</div>
      <div class="tiny muted">{{ t('claim.coolingBody') }}</div>
    </div>
    <div v-else-if="claims.length" class="grid g2">
      <div v-for="plan in claims" :key="plan.planId" class="card">
        <div class="row">
          <span class="num" style="font-weight:600">{{ plan.name || plan.planId }}</span>
          <span class="spacer"></span>
          <span class="chip warn">{{ t('claim.pending') }}</span>
        </div>
        <div v-if="campaignOf(plan)" class="small muted" style="margin-top:4px">{{ campaignOf(plan) }}</div>
        <div v-if="plan.description" class="small" style="margin-top:4px">{{ plan.description }}</div>
        <div v-for="(line, i) in grantLines(plan)" :key="i" class="small" style="margin-top:6px">{{ line }}</div>
        <div class="small muted" style="margin-top:10px">{{ effectiveText(plan.effectiveAt) }}</div>
        <div class="row" style="margin-top:10px;gap:8px">
          <span class="tiny muted" style="flex:1">{{ t('claim.startHint') }}</span>
          <button class="btn primary sm" :disabled="claimBusy" @click="startClaim(plan)">
            <Gift :size="12" />{{ claimBusy ? t('claim.claiming') : t('claim.claim') }}
          </button>
        </div>
      </div>
    </div>
    <div v-else class="card empty">
      <div class="small">{{ t('claim.emptyTitle') }}</div>
      <div class="tiny muted">{{ t('claim.emptyBody') }}</div>
    </div>

    <template v-if="probed.length">
      <div class="section-label">{{ t('claim.probedTitle') }}</div>
      <div class="card" style="display:grid;gap:8px">
        <div v-for="item in probed" :key="item.accountId + ':' + item.plan.planId" class="row" style="gap:8px;flex-wrap:wrap">
          <span class="small muted">{{ item.accountName }}</span>
          <span class="num">{{ item.plan.name || item.plan.planId }}</span>
          <span class="small muted">{{ effectiveText(item.plan.effectiveAt) }}</span>
          <span class="spacer"></span>
          <button class="btn primary sm" :disabled="claimBusy" @click="claimProbed(item)">
            <Gift :size="12" />{{ claimBusy ? t('claim.claiming') : t('claim.claim') }}
          </button>
        </div>
        <div class="tiny muted">{{ t('claim.probedHint') }}</div>
      </div>
    </template>

    <template v-if="activePlans.length">
      <div class="section-label">{{ t('claim.historyTitle') }}</div>
      <div class="card" style="display:grid;gap:8px">
        <div v-for="plan in activePlans" :key="plan.userPlanId || plan.planId" class="row" style="gap:8px">
          <span class="num">{{ plan.name || plan.planId }}</span>
          <span class="chip">{{ plan.status || t('claim.pending') }}</span>
          <span class="spacer"></span>
          <span class="small muted">{{ effectiveText(plan.effectiveAt) }}</span>
        </div>
      </div>
    </template>
    <div v-else-if="claimHistory.length" class="card" style="display:grid;gap:6px">
      <div v-for="(item, i) in claimHistory" :key="i" class="row" style="gap:8px">
        <span class="num">{{ item.planName || item.planId }}</span>
        <span class="spacer"></span>
        <span class="small muted">{{ formatTime(item.claimedAt, true) }}</span>
      </div>
    </div>

    <div class="section-label">{{ t('dash.allAccounts') }}</div>
    <div class="row" style="flex-wrap:wrap;gap:8px">
      <button v-for="a in store.accounts" :key="a.id" class="mini" @click="router.push('/accounts')">
        <i class="dot" :class="accountPct(a) == null ? '' : accountPct(a) < 20 ? 'off' : accountPct(a) < 50 ? 'warn' : 'on'"></i>
        {{ a.name }} <span class="num muted">{{ accountPct(a) == null ? t('common.dash') : accountPct(a).toFixed(0) + '%' }}</span>
      </button>
      <span v-if="!store.accounts.length" class="small muted">{{ t('common.noData') }}</span>
      <button class="mini" @click="router.push('/accounts')"><ArrowRight :size="12" />{{ t('dash.manageAccounts') }}</button>
    </div>
  </div>
</template>
