<script setup>
import { computed, onMounted } from 'vue'
import QuotaBar from '../components/QuotaBar.vue'
import { useAppStore } from '../store'
import { formatUnits, t } from '../i18n'
const store = useAppStore()
// 进入本页时重取：自动轮询会在后台落盘每日消耗，不能只靠启动时那一份
onMounted(() => store.loadUsage())
const days = computed(() => store.usage?.days || [])
const max = computed(() => Math.max(1, ...days.value.map((d) => d.total || 0)))
const fmt = (n) => n == null ? t('common.dash') : formatUnits(n)
const shortDate = (d) => d.slice(5).replace('-', '/')
const isPeak = (d) => (d.total || 0) > 0 && (d.total || 0) >= max.value
/// 额度条要的是**剩余**比例：优先 remaining/total，其次 100-percentUsed
function barRatio(a) {
  const q = a?.quota
  if (!q || q.isEmpty) return null
  if (typeof q.remaining === 'number' && typeof q.total === 'number' && q.total > 0) return (q.remaining / q.total) * 100
  if (typeof q.percentUsed === 'number') return 100 - q.percentUsed
  return null
}
</script>

<template>
  <div>
    <div class="grid g3" style="margin-bottom:14px">
      <div class="card stat"><div class="k">{{ t('usage.today') }}</div><div class="v num">{{ fmt(store.usage?.today) }}</div><div class="tiny muted">{{ store.usage?.todayKey }}</div></div>
      <div class="card stat"><div class="k">{{ t('usage.yesterday') }}</div><div class="v num">{{ fmt(store.usage?.yesterday) }}</div><div class="tiny muted">{{ t('usage.yesterdayHint') }}</div></div>
      <div class="card stat"><div class="k">{{ t('usage.week') }}</div><div class="v num">{{ fmt(store.usage?.week) }}</div><div class="tiny muted">{{ t('usage.weekHint') }}</div></div>
    </div>

    <div class="card" style="margin-bottom:14px">
      <h2>{{ t('usage.chartTitle', { n: days.length }) }}</h2>
      <div class="chart">
        <div v-for="d in days" :key="d.date" class="col" :class="{ peak: isPeak(d) }" :title="`${d.date} · ${fmt(d.total)}`">
          <span class="val">{{ fmt(d.total) }}</span>
          <div class="bar-track">
            <i :style="{ height: ((d.total || 0) / max * 100) + '%' }"></i>
          </div>
          <span class="date">{{ shortDate(d.date) }}</span>
        </div>
        <div v-if="!days.length" class="small muted" style="padding-bottom:16px">{{ t('usage.chartEmpty') }}</div>
      </div>
    </div>

    <div class="card">
      <h2 style="margin-bottom:8px">{{ t('usage.perAccount') }}</h2>
      <table class="table">
        <thead><tr><th>{{ t('usage.colAccount') }}</th><th>{{ t('usage.colToday') }}</th><th>{{ t('usage.colRemaining') }}</th><th style="width:210px">{{ t('usage.colRatio') }}</th></tr></thead>
        <tbody>
          <tr v-for="a in store.accounts" :key="a.id">
            <td style="font-weight:500">{{ a.name }}</td>
            <td class="num">{{ fmt(a.todayUsed) }}</td>
            <td class="num">{{ a.quota?.remaining != null ? fmt(a.quota.remaining) : t('common.dash') }}</td>
            <td>
              <div class="row" style="gap:10px">
                <div style="flex:1"><QuotaBar :ratio="barRatio(a)" :height="7" /></div>
                <span class="num small muted" style="width:36px;text-align:right">{{ barRatio(a) == null ? t('common.dash') : barRatio(a).toFixed(0) + '%' }}</span>
              </div>
            </td>
          </tr>
          <tr v-if="!store.accounts.length"><td colspan="4" class="muted small">{{ t('usage.noAccounts') }}</td></tr>
        </tbody>
      </table>
    </div>
  </div>
</template>
