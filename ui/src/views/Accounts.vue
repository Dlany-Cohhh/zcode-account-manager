<script setup>
import { ref, computed } from 'vue'
import { Save, Chrome, Download, RotateCcw, Search, ShieldCheck, AlertTriangle } from 'lucide-vue-next'
import AccountCard from '../components/AccountCard.vue'
import { useAppStore } from '../store'
import { t } from '../i18n'
const store = useAppStore()
const query = ref('')
const filtered = computed(() => store.accounts.filter((a) => !query.value || `${a.name}${a.email || ''}${a.userId}`.toLowerCase().includes(query.value.toLowerCase())))
const expiredAccounts = computed(() => store.accounts.filter((a) => a.sessionHealth?.status === 'expired' || a.sessionHealth?.status === 'invalid'))
const expiringAccounts = computed(() => store.accounts.filter((a) => a.sessionHealth?.status === 'expiring'))
// 本机 ZCode 当前登录的身份：有新登录但还没存成快照时用来解释空态
const detected = computed(() => (store.accounts.length ? null : store.overview?.fingerprint || null))

async function capture() {
  const ok = await store.ask({ title: t('dialog.captureTitle'), body: t('dialog.captureBody'), confirmText: t('dialog.captureConfirm') })
  if (ok) await store.captureCurrent()
}
/// 空态直接保存：用户点的就是这个按钮，不再二次确认
const captureQuick = () => store.captureCurrent()
const loginAdd = () => store.loginBrowserAdd()
const checkSessions = () => store.checkSessions()
</script>

<template>
  <div>
    <div class="row" style="margin-bottom:14px">
      <div class="row" style="position:relative">
        <Search :size="14" class="muted" style="position:absolute;left:10px" />
        <input class="input" v-model="query" :placeholder="t('accounts.search')" style="width:210px;padding-left:30px" />
      </div>
      <span class="spacer"></span>
      <button class="btn ghost" :disabled="store.busy.backup_pick_path || store.busy.backup_export" @click="store.exportBackup(null)"><Download :size="13" />{{ t('accounts.exportAll') }}</button>
      <button class="btn ghost" :disabled="store.busy.account_rollback" @click="store.rollback()"><RotateCcw :size="13" />{{ t('accounts.rollback') }}</button>
      <button class="btn" :disabled="store.busy.account_check_sessions || !store.accounts.length" @click="checkSessions"><ShieldCheck :size="13" />{{ t('accounts.checkSessions') }}</button>
      <button class="btn" :disabled="store.busy.account_capture" @click="capture"><Save :size="13" />{{ t('accounts.saveCurrent') }}</button>
      <button class="btn primary" :disabled="store.busy.login_browser_add" @click="loginAdd"><Chrome :size="13" />{{ t('accounts.loginAdd') }}</button>
    </div>

    <div v-if="expiredAccounts.length" class="session-banner">
      <AlertTriangle :size="15" class="danger-text" style="flex:none" />
      <span style="flex:1;min-width:0">
        {{ t('accounts.expiredBanner', { n: expiredAccounts.length, names: expiredAccounts.map((a) => a.name).join(' / ') }) }}
      </span>
      <button class="btn sm danger" :disabled="store.busy.login_browser_add" @click="loginAdd">
        <Chrome :size="12" />{{ t('card.relogin') }}
      </button>
    </div>
    <div v-else-if="expiringAccounts.length" class="session-banner warn">
      <AlertTriangle :size="15" class="accent-text" style="flex:none" />
      <span style="flex:1;min-width:0">
        {{ t('accounts.expiringBanner', { n: expiringAccounts.length, names: expiringAccounts.map((a) => a.name).join(' / ') }) }}
      </span>
    </div>

    <div v-if="filtered.length" class="grid g2">
      <AccountCard v-for="a in filtered" :key="a.id" :account="a" :current="store.isCurrent(a.id)" />
    </div>

    <!-- 空态一：本机已登录 ZCode，但还没存成快照 —— 直接给出这一个动作 -->
    <div v-else-if="detected" class="card empty">
      <div>{{ t('accounts.detected') }}</div>
      <div class="row" style="justify-content:center;gap:8px;margin-top:8px">
        <span class="chip">{{ detected.name || detected.email }}</span>
        <span class="small muted num">{{ detected.email }}</span>
        <span class="small muted num">#{{ detected.shortId }}</span>
      </div>
      <button class="btn primary" style="margin-top:14px" :disabled="store.busy.account_capture" @click="captureQuick">
        <Save :size="13" />{{ t('accounts.adoptNow') }}
      </button>
      <div class="small muted" style="margin-top:10px">{{ t('accounts.adoptHint') }}</div>
    </div>

    <!-- 空态二：没有登录态，也没有快照 -->
    <div v-else class="card empty">
      <div>{{ store.accounts.length ? t('accounts.noMatch') : t('accounts.noSnapshots') }}</div>
      <div class="small">{{ t('accounts.hint') }}</div>
    </div>
  </div>
</template>
