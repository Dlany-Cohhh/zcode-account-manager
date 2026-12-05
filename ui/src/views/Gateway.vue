<script setup>
import { ref, computed, onMounted, watch } from 'vue'
import { ExternalLink, Play, Square, RotateCw, Copy, CloudUpload, KeyRound, Trash2, Import, ScrollText } from 'lucide-vue-next'
import StatusPill from '../components/StatusPill.vue'
import { useAppStore } from '../store'
import { call } from '../api'
import { formatDate, formatTime, formatUnits, t } from '../i18n'
const store = useAppStore()
const keyName = ref('')
const showKey = ref(false)
const newKey = ref(null)
const gw = computed(() => store.gateway)
const gwPort = computed(() => gw.value?.gatewayPort || 6780)
const webPort = computed(() => gw.value?.webPort || 6789)
const apiKey = computed(() => store.settings?.gateway?.gatewayKey || '')
// 空密钥必须显示「未配置」：旧写法用 length || 8 兜底，空值也会露出 8 个圆点，
// 看着像配好了，点「查询可用模型」却报「网关密钥未配置」。
const maskedKey = computed(() => !apiKey.value
  ? t('gw.keyNotSet')
  : showKey.value ? apiKey.value : '•'.repeat(Math.min(12, apiKey.value.length)))

async function copy(text) {
  try { await navigator.clipboard.writeText(text); store.toast('ok', t('toast.copied'), '') }
  catch { store.toast('bad', t('toast.copyFailed'), t('toast.copyFailedBody')) }
}
async function start() { await store.gatewayAction('gateway_start') }
async function restart() {
  const ok = await store.ask({ title: t('gw.restartTitle'), body: t('gw.restartBody'), confirmText: t('gw.restartConfirm') })
  if (ok) await store.gatewayAction('gateway_restart')
}
async function stop() {
  const ok = await store.ask({ title: t('gw.stopTitle'), body: t('gw.stopBody'), confirmText: t('gw.stopConfirm') })
  if (ok) await store.gatewayAction('gateway_stop')
}
async function importLocal() {
  const ok = await store.ask({ title: t('gw.importLocalTitle'), body: t('gw.importLocalBody'), confirmText: t('gw.importLocalConfirm') })
  if (!ok) return
  const r = await store.run('gateway_import_local', {}, t('act.pushGateway'))
  if (r) { store.toast('ok', t('toast.importedGw'), t('toast.importedGwBody', { n: r.imported ?? 1 })); await store.loadGatewayAccounts() }
}
async function createKey() {
  if (!keyName.value.trim()) return
  const r = await store.run('gateway_key_create', { name: keyName.value.trim() }, t('act.createKey'))
  // 网关只在创建这一次返回明文（字段名 secret），之后任何接口都拿不到，必须当场展示
  if (r) { newKey.value = r.secret || null; keyName.value = ''; await store.loadGatewayKeys(); store.toast('ok', t('toast.keyCreated'), r.secret ? t('toast.keyCreatedBody') : t('toast.keyCreatedNoSecret')) }
}
async function deleteKey(id) {
  const ok = await store.ask({ title: t('gw.keyDeleteTitle'), body: t('gw.keyDeleteBody'), danger: true, confirmText: t('gw.keyDeleteConfirm') })
  if (!ok) return
  const r = await store.run('gateway_key_delete', { id }, t('act.deleteKey'))
  if (r !== null) { await store.loadGatewayKeys(); store.toast('ok', t('toast.keyDeleted'), '') }
}
async function queryModels() {
  // 后端 gateway_models 要求 settings.gateway.gatewayKey 非空；提前拦截，给可操作的引导而不是后端报错
  if (!apiKey.value) { store.toast('bad', t('gw.queryModels'), t('gw.queryModelsNoKey')); return }
  const m = await store.run('gateway_models', {}, t('act.queryModels'))
  if (m) { store.models = m; store.toast('ok', t('toast.modelsUpdated'), m.join(', ')) }
}
const openDashboard = () => call('open_external', { url: `http://127.0.0.1:${webPort.value}/` })
  .catch((e) => store.toast('bad', t('toast.openFailed'), String(e?.message || e)))
const fmt = (n) => n == null ? t('common.dash') : formatUnits(n)

/// 网关的时间字段可能是 RFC3339 字符串，也可能是秒/毫秒时间戳，统一转成本地时间显示
function gatewayTime(value) {
  if (value == null || value === '') return t('common.dash')
  const text = String(value)
  const epoch = /^\d+$/.test(text) ? Number(text) : NaN
  const date = Number.isFinite(epoch) ? new Date(epoch < 1e12 ? epoch * 1000 : epoch) : new Date(text)
  return formatTime(date)
}

// ---- 运行日志：读网关落盘日志的尾部（后端已脱敏），网关没在运行也能看 ----
const logLines = ref([])
async function loadLogs() {
  logLines.value = (await store.run('gateway_log_tail', { lines: 200 }, t('act.gwLogs'))) || []
}
onMounted(loadLogs)
// 启动 / 停止 / 重启之后日志一定变了，跟着运行状态重读
watch(() => gw.value?.running, loadLogs)

// ---- 网关库（离线只读读 SQLite，不依赖网关运行、不碰凭据）----
const db = computed(() => store.gatewayDb)
const dbAccounts = computed(() => db.value?.accounts || [])
const dbClaims = computed(() => db.value?.claims || [])
const claimOf = (id) => dbClaims.value.find((c) => c.accountId === id) || null
// 余额可能有多档模型；上游没下发时保持空数组，由 UI 明说「未下发」而不是编 0
const balanceText = (acc) => (acc.balances || []).map((b) =>
  `${b.name} ${formatUnits(b.remaining)}/${formatUnits(b.total)}`
)
const dbReason = computed(() => {
  const reason = db.value?.reason
  if (reason === 'gateway-missing') return t('gwdb.reasonGatewayMissing')
  if (reason === 'db-missing') return t('gwdb.reasonDbMissing')
  return reason || t('common.dash')
})
const claimText = (id) => {
  const c = claimOf(id)
  if (!c) return t('gwdb.claimNone')
  return t('gwdb.claimRatio', { ok: c.succeeded, total: c.attempts })
}
</script>

<template>
  <div>
    <div class="card row" style="margin-bottom:14px">
      <i class="dot" :class="gw?.running ? 'on' : ''" style="width:10px;height:10px"></i>
      <div>
        <div style="font-weight:500">zcode2api sidecar <span class="num muted small">v{{ gw?.version || t('common.dash') }}</span></div>
        <div class="num small muted">
          {{ gw?.running ? t('gw.pidLine', { pid: gw.pid, web: webPort, port: gwPort }) : t('gw.notRunning') }}
          {{ gw?.managed ? t('gw.managed') : gw?.running ? t('gw.adopted') : '' }}
        </div>
        <div v-if="gw?.error && !gw.running" class="small" style="color:var(--text-3)">{{ gw.error }}</div>
      </div>
      <span class="spacer"></span>
      <button v-if="gw?.running" class="btn" @click="openDashboard"><ExternalLink :size="13" />{{ t('gw.openConsole') }}</button>
      <button v-if="gw?.running" class="btn" :disabled="store.busy.gateway_restart || store.busy.gateway_stop" @click="restart"><RotateCw :size="13" />{{ t('gw.restart') }}</button>
      <button v-if="gw?.running" class="btn" :disabled="store.busy.gateway_stop || store.busy.gateway_restart" @click="stop"><Square :size="13" />{{ t('gw.stop') }}</button>
      <button v-else class="btn primary" :disabled="store.busy.gateway_start" @click="start"><Play :size="13" />{{ t('gw.start') }}</button>
    </div>

    <div class="grid g2" style="margin-bottom:14px">
      <div class="card">
        <div class="section-label" style="margin-top:0">{{ t('gw.ideConfig') }}</div>
        <div class="mono-block"><span>Base URL <span class="mask">http://127.0.0.1:{{ gwPort }}/v1</span></span><button class="iconbtn" @click="copy(`http://127.0.0.1:${gwPort}/v1`)"><Copy :size="13" /></button></div>
        <div class="mono-block"><span>API Key <span class="mask" :class="{ 'muted': !apiKey }">{{ maskedKey }}</span></span><button class="iconbtn" :disabled="!apiKey" :title="apiKey ? '' : t('gw.keyNotSet')" @click="showKey = !showKey"><KeyRound :size="13" /></button></div>
        <div class="mono-block"><span>Model <span class="mask">GLM-5.4</span></span><button class="iconbtn" @click="copy(store.models?.[0] || 'GLM-5.4')"><Copy :size="13" /></button></div>
        <div class="section-label">{{ t('gw.claudeConfig') }}</div>
        <div class="mono-block"><span>Base URL <span class="mask">http://127.0.0.1:{{ gwPort }}</span></span><button class="iconbtn" @click="copy(`http://127.0.0.1:${gwPort}`)"><Copy :size="13" /></button></div>
        <div class="small muted">{{ t('gw.keyHint') }}</div>
        <div class="row" style="margin-top:10px;gap:6px">
          <button class="btn sm" :disabled="store.busy.gateway_models" @click="queryModels">{{ t('gw.queryModels') }}</button>
          <span v-if="store.models?.length" class="small muted num">{{ store.models.join(' · ') }}</span>
        </div>
      </div>

      <div class="card">
        <div class="section-label" style="margin-top:0">{{ t('gw.poolAccounts') }} <button class="btn sm" style="margin-left:8px" :disabled="store.busy.gateway_import_local" @click="importLocal"><CloudUpload :size="12" />{{ t('gw.importLocal') }}</button></div>
        <table class="table">
          <thead><tr><th>{{ t('gw.colAccount') }}</th><th>{{ t('gw.colStatus') }}</th><th>{{ t('gw.colRemaining') }}</th><th>{{ t('gw.colJwt') }}</th></tr></thead>
          <tbody>
            <tr v-for="a in store.gatewayAccounts" :key="a.id">
              <td>{{ a.label || a.customerId || a.id }}</td>
              <td><StatusPill :status="a.status" /></td>
              <td class="num">{{ fmt(a.remaining) }}</td>
              <td class="small muted">{{ a.hasZcodeJwt ? t('gw.jwtYes') : t('gw.jwtNo') }}</td>
            </tr>
            <tr v-if="store.gatewayAccountsError"><td colspan="4" class="small" style="color:var(--danger)">{{ t('gw.loadError', { msg: store.gatewayAccountsError }) }}</td></tr>
            <tr v-else-if="!store.gatewayAccounts.length"><td colspan="4" class="muted small">{{ t('gw.poolEmpty') }}</td></tr>
          </tbody>
        </table>
        <div class="section-label">{{ t('gw.usage') }}</div>
        <div class="row small num" style="gap:16px">
          <span>{{ t('gw.requests', { n: store.gatewayUsage?.totalRequests ?? t('common.dash') }) }}</span>
          <span>{{ t('gw.okRequests', { n: store.gatewayUsage?.okRequests ?? t('common.dash') }) }}</span>
          <span>{{ t('gw.tokens', { n: fmt(store.gatewayUsage?.totalTokens) }) }}</span>
        </div>
      </div>
    </div>

    <div class="grid g2">
      <div class="card">
        <div class="section-label" style="margin-top:0">{{ t('gw.keys') }}</div>
        <div class="row" style="margin-bottom:10px">
          <input class="input" v-model="keyName" :placeholder="t('gw.keyPlaceholder')" style="flex:1" @keydown.enter="createKey" />
          <button class="btn primary" :disabled="store.busy.gateway_key_create || !keyName.trim()" @click="createKey">{{ t('gw.create') }}</button>
        </div>
        <div v-if="newKey" class="mono-block new-key"><span>{{ t('gw.newKey', { key: newKey }) }}</span><button class="iconbtn" :title="t('gw.copyKey')" @click="copy(newKey)"><Copy :size="13" /></button></div>
        <table class="table">
          <thead><tr><th>{{ t('gw.colName') }}</th><th>{{ t('gw.colLastUsed') }}</th><th></th></tr></thead>
          <tbody>
            <tr v-for="k in store.gatewayKeys" :key="k.id">
              <td>{{ k.name || k.id }}</td>
              <td class="small muted num">{{ gatewayTime(k.lastUsedAt) }}</td>
              <td><button class="iconbtn bad" :title="t('gw.keyDeleteTitle')" @click="deleteKey(k.id)"><Trash2 :size="13" /></button></td>
            </tr>
            <tr v-if="store.gatewayKeysError"><td colspan="3" class="small" style="color:var(--danger)">{{ t('gw.loadError', { msg: store.gatewayKeysError }) }}</td></tr>
            <tr v-else-if="!store.gatewayKeys.length"><td colspan="3" class="muted small">{{ t('gw.noKeys') }}</td></tr>
          </tbody>
        </table>
      </div>
      <div class="card">
        <div class="section-label" style="margin-top:0">
          {{ t('gw.logs') }}
          <span class="chip" style="margin-left:8px">{{ t('gw.logsRedacted') }}</span>
          <button class="btn sm" style="margin-left:8px" :disabled="store.busy.gateway_log_tail" @click="loadLogs"><ScrollText :size="12" />{{ t('gw.logsReload') }}</button>
        </div>
        <div class="log">
          <div v-for="(line, i) in logLines" :key="i" class="log-line">{{ line }}</div>
          <div v-if="!logLines.length" class="muted">{{ t('gw.logsEmpty') }}</div>
        </div>
        <div class="small muted" style="margin-top:8px">{{ t('gw.logsSource') }}</div>
        <div class="small muted" style="margin-top:8px">{{ t('gw.console') }}<span class="num">http://127.0.0.1:{{ webPort }}/</span></div>
      </div>
    </div>

    <div class="card" style="margin-top:14px">
      <div class="section-label" style="margin-top:0">
        {{ t('gwdb.title') }}
        <span class="chip" style="margin-left:8px">{{ t('gwdb.noCred') }}</span>
        <button class="btn sm" style="margin-left:8px" @click="store.loadGatewayDb()">{{ t('gwdb.reload') }}</button>
        <button class="btn sm primary" style="margin-left:8px" :disabled="store.busy.gateway_import_accounts" @click="store.importGatewayAccounts()">
          <Import :size="12" />{{ t('gwdb.import') }}
        </button>
      </div>
      <template v-if="db?.available">
        <div class="small muted num" style="margin-bottom:6px">{{ t('gwdb.source', { path: db.dbPath }) }}</div>
        <div class="small muted num" style="margin-bottom:8px">
          {{ t('gwdb.stats', {
            points: db.quotaPoints,
            first: db.quotaFirstAt ? formatTime(db.quotaFirstAt, true) : t('common.dash'),
            last: db.quotaLastAt ? formatTime(db.quotaLastAt, true) : t('common.dash'),
            usage: db.usageRequests,
            keys: db.keys,
          }) }}
        </div>
        <table v-if="dbAccounts.length" class="table">
          <thead><tr>
            <th>{{ t('gwdb.colAccount') }}</th>
            <th>{{ t('gwdb.colStatus') }}</th>
            <th>{{ t('gwdb.colBalance') }}</th>
            <th>{{ t('gwdb.colCard') }}</th>
            <th>{{ t('gwdb.colClaim') }}</th>
          </tr></thead>
          <tbody>
            <tr v-for="acc in dbAccounts" :key="acc.id">
              <td>
                <div>{{ acc.label || acc.id }}</div>
                <div class="tiny muted num">{{ acc.id }} · {{ acc.family }}</div>
              </td>
              <td><StatusPill :status="acc.status" /></td>
              <td class="small">
                <template v-if="balanceText(acc).length">
                  <div v-for="(line, i) in balanceText(acc)" :key="i" class="num">{{ line }}</div>
                </template>
                <span v-else class="muted">{{ t('gwdb.noBalance') }}</span>
              </td>
              <td class="small num">{{ formatDate(acc.cardExpiresAt) }}</td>
              <td class="small">
                <div>{{ claimText(acc.id) }}</div>
                <div v-if="claimOf(acc.id)" class="tiny muted num">
                  <template v-if="claimOf(acc.id).lastOk && claimOf(acc.id).lastOkAt">
                    {{ t('gwdb.lastOkAt', { time: formatTime(claimOf(acc.id).lastOkAt, true) }) }}
                  </template>
                  <template v-else-if="!claimOf(acc.id).lastOk">
                    {{ t('gwdb.lastFail', { code: claimOf(acc.id).lastCode || t('common.dash') }) }}
                  </template>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
        <div v-else class="small muted">{{ t('gwdb.empty') }}</div>
        <div class="small muted" style="margin-top:10px">{{ t('gwdb.note') }}</div>
      </template>
      <div v-else class="small muted">{{ t('gwdb.unavailable', { reason: dbReason }) }}</div>
    </div>
  </div>
</template>
