<script setup>
import { ref, computed } from 'vue'
import { Save, Chrome, Download, RotateCcw, Search } from 'lucide-vue-next'
import AccountCard from '../components/AccountCard.vue'
import { useAppStore } from '../store'
import { t } from '../i18n'
const store = useAppStore()
const query = ref('')
const filtered = computed(() => store.accounts.filter((a) => !query.value || `${a.name}${a.email || ''}${a.userId}`.toLowerCase().includes(query.value.toLowerCase())))
// 本机 ZCode 当前登录的身份：有新登录但还没存成快照时用来解释空态
const detected = computed(() => (store.accounts.length ? null : store.overview?.fingerprint || null))

async function capture() {
  const ok = await store.ask({ title: t('dialog.captureTitle'), body: t('dialog.captureBody'), confirmText: t('dialog.captureConfirm') })
  if (ok) await store.captureCurrent()
}
/// 空态直接保存：用户点的就是这个按钮，不再二次确认
const captureQuick = () => store.captureCurrent()
async function loginAdd() {
  const ok = await store.ask({ title: t('dialog.loginTitle'), body: t('dialog.loginBody'), confirmText: t('dialog.loginConfirm') })
  if (!ok) return
  // 登录走本机网关的 OAuth 流程：浏览器完成授权，回调由网关接，账号落进网关账号池后按既有链路导入
  const r = await store.run('gateway_oauth_login', { provider: 'zai' }, t('act.browserLogin'))
  if (!r) return
  const list = r.imported || []
  const fresh = list.filter((a) => a.created)
  store.toast('ok', t('toast.loginDone'), fresh.length ? fresh.map((a) => a.name).join('、') : t('toast.loginNoNew'))
  await Promise.allSettled([store.loadOverview(), store.loadGatewayDb()])
}
</script>

<template>
  <div>
    <div class="row" style="margin-bottom:14px">
      <div class="row" style="position:relative">
        <Search :size="14" class="muted" style="position:absolute;left:10px" />
        <input class="input" v-model="query" :placeholder="t('accounts.search')" style="width:210px;padding-left:30px" />
      </div>
      <span class="spacer"></span>
      <button class="btn" :disabled="store.busy.account_capture" @click="capture"><Save :size="13" />{{ t('accounts.saveCurrent') }}</button>
      <!-- 禁用状态必须跟实际调用的命令（gateway_oauth_login）走：授权最长等 5 分钟，期间不能再发起第二个流程 -->
      <button class="btn primary" :disabled="store.busy.gateway_oauth_login" @click="loginAdd"><Chrome :size="13" />{{ t('accounts.loginAdd') }}</button>
      <!-- 备份只导出不导入：全部账号在这里导出，单个账号在卡片上导出 -->
      <button class="btn" :disabled="store.busy.backup_pick_path || store.busy.backup_export" @click="store.exportBackup(null)"><Download :size="13" />{{ t('accounts.exportAll') }}</button>
      <button class="btn" :disabled="store.busy.account_rollback" @click="store.rollback()"><RotateCcw :size="13" />{{ t('accounts.rollback') }}</button>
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
