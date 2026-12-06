<script setup>
import { computed } from 'vue'
import { RefreshCw, Clock3, ArrowRight, Gift, AlertTriangle } from 'lucide-vue-next'
import { useRouter } from 'vue-router'
import RingGauge from '../components/RingGauge.vue'
import QuotaBar from '../components/QuotaBar.vue'
import StatusPill from '../components/StatusPill.vue'
import { useAppStore } from '../store'
import { formatShortDateTime, formatTime, formatUnits, t } from '../i18n'

const store = useAppStore()
const router = useRouter()
const current = computed(() => store.current)
const expiredAccounts = computed(() => store.accounts.filter((a) => a.sessionHealth?.status === 'expired' || a.sessionHealth?.status === 'invalid'))
const quota = computed(() => current.value?.quota)
const ratio = computed(() => {
  const q = quota.value
  if (!q || q.isEmpty) return null
  if (typeof q.remaining === 'number' && typeof q.total === 'number' && q.total > 0) return (q.remaining / q.total) * 100
  if (typeof q.percentUsed === 'number') return 100 - q.percentUsed
  return null
})
const currentStatus = computed(() => {
  const hs = current.value?.sessionHealth?.status
  if (hs === 'expired' || hs === 'invalid' || hs === 'expiring') return hs
  return current.value?.tokenStatus || (ratio.value != null && ratio.value <= 0 ? 'exhausted' : 'active')
})
const fmt = (n) => n == null ? t('common.dash') : formatUnits(n)
const statusTime = computed(() => {
  const at = current.value?.quotaRefreshedAt || quota.value?.usageObservedAt
  return at ? formatTime(at) : t('common.dash')
})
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
function accountPct(a) {
  const q = a?.quota
  if (!q || q.isEmpty) return null
  if (typeof q.remaining === 'number' && typeof q.total === 'number' && q.total > 0) return (q.remaining / q.total) * 100
  if (typeof q.percentUsed === 'number') return 100 - q.percentUsed
  return null
}
const claims = computed(() => store.claim?.plans || [])
const grantLines = (plan) => (plan.grants || []).map((g) =>
  t('claim.grant', { name: g.name, units: formatUnits(g.units), period: t(`period.${g.period || 'once'}`) })
)
const effectiveText = (at) =>
  at == null ? t('claim.effectiveUnknown') : at === 0 ? t('claim.effectiveNow') : t('claim.effectiveAt', { time: formatTime(at, true) })

const claimBusy = computed(() => !!store.busy.claim_refresh || !!store.busy.claim_refresh_all || !!store.busy.claim_start)
const claimAllBusy = computed(() => !!store.busy.claim_refresh_all || store.claimQueueTotal > 0)
const autoClaimOn = computed(() => !!store.settings?.autoClaim)
const claimError = computed(() => store.claim?.error || null)
const cooling = computed(() => {
  const state = store.claim?.cooling
  if (!state?.active) return ''
  return t('claim.cooling', { mins: Math.max(1, Math.ceil((state.remainingSecs || 0) / 60)) })
})
const activePlans = computed(() => store.claimCurrent?.plans || [])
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
      <span class="num" style="font-weight:600;color:var(--text-1)">{{ current?.name || store.overview?.fingerprint?.name || store.overview?.fingerprint?.email || t('titlebar.noAccount') }}</span>
      <span class="spacer"></span>
      <span class="small muted num">{{ t('dash.lastUpdated', { time: statusTime }) }}</span>
      <button class="btn sm" :disabled="store.busy.quota_refresh" @click="store.refreshQuota"><RefreshCw :size="12" />{{ t('dash.refresh') }}</button>
    </div>

    <div v-if="expiredAccounts.length" class="session-banner">
      <AlertTriangle :size="15" class="danger-text" style="flex:none" />
      <span style="flex:1;min-width:0">
        {{ t('accounts.expiredBanner', { n: expiredAccounts.length, names: expiredAccounts.map((a) => a.name).join(' / ') }) }}
      </span>
      <button class="btn sm danger" @click="router.push('/accounts')">
        {{ t('toast.sessionGoAccounts') }}<ArrowRight :size="12" />
      </button>
    </div>

    <div v-if="current" class="cockpit-grid">
      <!-- 左侧：精密表盘 + 2x2 细线分隔指标阵 -->
      <section class="card dial-card">
        <div class="row">
          <h2>{{ current.name }}</h2>
          <span class="spacer"></span>
          <StatusPill :status="currentStatus" />
        </div>

        <div class="dial-stage">
          <RingGauge :ratio="ratio" :size="198" />
          <span v-if="quota?.items?.length" class="chip warn"><Clock3 :size="12" />{{ predictText }}</span>
        </div>

        <div class="stat-matrix">
          <div class="stat-cell">
            <div class="k">{{ t('stat.todayUsed') }}</div>
            <div class="v num">{{ fmt(store.summary.today) }}</div>
          </div>
          <div class="stat-cell">
            <div class="k">{{ t('stat.allRemaining') }}</div>
            <div class="v num">{{ fmt(store.summary.allRemaining) }}</div>
          </div>
          <div class="stat-cell">
            <div class="k">{{ t('stat.lowAccounts') }}</div>
            <div class="v num" :class="store.summary.lowCount ? 'danger-text' : ''">{{ store.summary.lowCount ?? 0 }}</div>
          </div>
          <div class="stat-cell">
            <div class="k">{{ t('stat.snapshots') }}</div>
            <div class="v num">{{ store.accounts.length }}</div>
          </div>
        </div>
      </section>

      <!-- 右侧：模型配额分布 + 活动奖励 -->
      <div class="cockpit-right">
        <section class="card">
          <div class="row" style="margin-bottom:12px">
            <h2>{{ t('ring.label') }}</h2>
            <span class="spacer"></span>
            <span class="tiny muted num">{{ quota?.items?.length || 0 }}</span>
          </div>
          <div v-if="quota?.items?.length" style="display:grid;gap:10px">
            <div v-for="item in quota.items" :key="item.entitlementId || item.name" class="model-row">
              <div class="row" style="justify-content:space-between">
                <span class="small" style="font-weight:500">{{ item.name }}</span>
                <span class="small num muted">{{ itemRatio(item) == null ? t('common.dash') : itemRatio(item).toFixed(0) + '%' }}</span>
              </div>
              <QuotaBar :ratio="itemRatio(item)" :height="7" />
              <div class="num tiny muted row" style="justify-content:space-between;gap:8px">
                <span>{{ t('dash.usedRatio', { used: fmt(item.used), total: fmt(item.total) }) }}</span>
                <span v-if="item.expiresAt">{{ t('common.validUntil', { time: formatShortDateTime(item.expiresAt) }) }}</span>
              </div>
            </div>
          </div>
          <div v-else class="small muted" style="padding:16px 0;text-align:center">{{ t('dash.noQuota') }}</div>
        </section>

        <section class="card">
          <div class="row" style="margin-bottom:12px;flex-wrap:wrap">
            <h2>{{ t('claim.title') }}</h2>
            <span v-if="store.claimQueueTotal > 0" class="chip warn">
              {{ t('claim.queueProgress', { done: Math.min(store.claimQueueDone + 1, store.claimQueueTotal), total: store.claimQueueTotal }) }}
            </span>
            <span class="spacer"></span>
            <label class="row small muted" style="gap:6px;cursor:pointer" :title="t('set.autoClaimHint')">
              <span>{{ t('claim.autoShort') }}</span>
              <button class="switch" :class="{ on: autoClaimOn }" :disabled="store.busy.settings_update" @click="store.toggleAutoClaim"><i></i></button>
            </label>
            <button class="btn sm primary" :disabled="claimAllBusy || !store.accounts.length" @click="store.claimAllAccounts">
              <Gift :size="12" />{{ claimAllBusy ? t('claim.claimingAll') : t('claim.claimAll') }}
            </button>
            <button class="btn sm ghost" :disabled="claimBusy" @click="refreshClaim"><RefreshCw :size="12" />{{ t('claim.refresh') }}</button>
          </div>

          <div v-if="claimError" class="small muted" style="padding:12px 0;text-align:center">
            <div>{{ claimError }}</div>
            <div class="tiny muted" style="margin-top:4px">{{ t('claim.emptyBody') }}</div>
          </div>
          <div v-else-if="cooling" class="small muted" style="padding:12px 0;text-align:center">
            <div>{{ cooling }}</div>
            <div class="tiny muted" style="margin-top:4px">{{ t('claim.coolingBody') }}</div>
          </div>
          <div v-else-if="claims.length" style="display:grid;gap:10px">
            <div v-for="plan in claims" :key="plan.planId" class="reward-row">
              <div class="reward-icon"><Gift :size="17" /></div>
              <div style="flex:1;min-width:0">
                <div class="row" style="gap:6px">
                  <span style="font-weight:600">{{ plan.name || plan.planId }}</span>
                  <span class="chip warn">{{ t('claim.pending') }}</span>
                </div>
                <div v-if="campaignOf(plan)" class="tiny muted" style="margin-top:2px">{{ campaignOf(plan) }}</div>
                <div v-for="(line, i) in grantLines(plan)" :key="i" class="tiny muted" style="margin-top:2px">{{ line }}</div>
                <div class="tiny muted" style="margin-top:3px">{{ effectiveText(plan.effectiveAt) }}</div>
              </div>
              <button class="btn primary sm pill" :disabled="claimBusy" @click="startClaim(plan)">
                {{ claimBusy ? t('claim.claiming') : t('claim.claim') }}
              </button>
            </div>
          </div>
          <div v-else class="small muted" style="padding:14px 0;text-align:center">
            <div>{{ t('claim.emptyTitle') }}</div>
            <div class="tiny muted" style="margin-top:4px">{{ t('claim.emptyBody') }}</div>
          </div>
        </section>
      </div>
    </div>
    <div v-else class="card empty">
      <div class="small">{{ t('empty.noAccounts') }}</div>
      <button class="btn primary" @click="router.push('/accounts')">{{ t('empty.addFirst') }}</button>
    </div>

    <template v-if="probed.length">
      <div class="section-label">{{ t('claim.probedTitle') }}</div>
      <div class="card" style="display:grid;gap:8px">
        <div v-for="item in probed" :key="item.accountId + ':' + item.plan.planId" class="row" style="gap:8px;flex-wrap:wrap">
          <span class="small muted">{{ item.accountName }}</span>
          <span class="num">{{ item.plan.name || item.plan.planId }}</span>
          <span class="small muted">{{ effectiveText(item.plan.effectiveAt) }}</span>
          <span class="spacer"></span>
          <button class="btn primary sm pill" :disabled="claimBusy" @click="claimProbed(item)">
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
    <div v-else-if="claimHistory.length" class="card" style="display:grid;gap:6px;margin-top:12px">
      <div v-for="(item, i) in claimHistory" :key="i" class="row" style="gap:8px">
        <span class="num">{{ item.planName || item.planId }}</span>
        <span class="spacer"></span>
        <span class="small muted">{{ formatTime(item.claimedAt, true) }}</span>
      </div>
    </div>

    <div class="section-label">{{ t('dash.allAccounts') }}</div>
    <div class="row" style="flex-wrap:wrap;gap:8px">
      <button v-for="a in store.accounts" :key="a.id" class="mini" @click="router.push('/accounts')">
        <i class="dot" :class="a.sessionHealth?.status === 'expired' || a.sessionHealth?.status === 'invalid' ? 'off' : accountPct(a) == null ? '' : accountPct(a) < 20 ? 'off' : accountPct(a) < 50 ? 'warn' : 'on'"></i>
        {{ a.name }} <span class="num muted">{{ accountPct(a) == null ? t('common.dash') : accountPct(a).toFixed(0) + '%' }}</span>
      </button>
      <span v-if="!store.accounts.length" class="small muted">{{ t('common.noData') }}</span>
      <button class="mini" @click="router.push('/accounts')"><ArrowRight :size="12" />{{ t('dash.manageAccounts') }}</button>
    </div>
  </div>
</template>
