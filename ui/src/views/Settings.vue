<script setup>
import { reactive, ref, watch, onMounted, computed } from 'vue'
import { FolderOpen, Download, Rocket, ArrowRightLeft, SlidersHorizontal, Bell, Gift, Database, Save } from 'lucide-vue-next'
import { useAppStore } from '../store'
import { call } from '../api'
import { LANGUAGE_OPTIONS, applyLanguage, t } from '../i18n'

const store = useAppStore()
const clone = (value) => JSON.parse(JSON.stringify(value ?? {}))
const form = reactive({})
let saved = ''
const activeTab = ref('window')

watch(() => store.settings, (s) => {
  if (!s) return
  const incoming = clone(s)
  if (!saved) {
    Object.assign(form, incoming)
  } else {
    const previous = JSON.parse(saved)
    for (const key of Object.keys(incoming)) {
      if (JSON.stringify(form[key]) === JSON.stringify(previous[key])) form[key] = incoming[key]
    }
  }
  saved = JSON.stringify(incoming)
}, { immediate: true, deep: true })

const dirty = computed(() => {
  if (!saved) return false
  const prev = JSON.parse(saved)
  const fields = ['pollIntervalMinutes', 'lowQuotaThresholdPct', 'notifyCooldownMinutes', 'clientAppVersion', 'zcodeExe']
  return fields.some((k) => String(form[k] ?? '') !== String(prev[k] ?? ''))
})

const buddyDir = ref('')
const autostart = ref(false)
onMounted(async () => {
  try { autostart.value = await call('autostart_status') } catch { autostart.value = false }
})

async function toggleAutostart() {
  try {
    const next = await call('autostart_set', { enable: !autostart.value })
    autostart.value = !!next
    store.toast('ok', next ? t('toast.autoStartOn') : t('toast.autoStartOff'), next ? t('toast.autoStartOnBody') : '')
  } catch (e) {
    store.toast('bad', t('toast.autoStartFailed'), String(e))
  }
}

async function toggleField(key) {
  const next = !form[key]
  form[key] = next
  await store.saveSettings({ [key]: next })
}

async function setTheme(value) {
  form.theme = value
  await store.saveSettings({ theme: value })
}

async function setLanguage(value) {
  applyLanguage(value)
  form.language = value
  if (!(await store.saveSettings({ language: value }))) return
  try { await call('tray_refresh_language') } catch { /* 托盘未创建时忽略 */ }
}

function previewTransparency(e) {
  const val = Math.max(0, Math.min(30, Number(e.target.value) || 0))
  form.transparency = val
  call('window_set_transparency', { transparency: val }).catch(() => {})
}

async function commitTransparency() {
  const val = Math.max(0, Math.min(30, Number(form.transparency) || 0))
  form.transparency = val
  await store.saveSettings({ transparency: val })
}

function clampNumber(value, fallback, min, max) {
  const number = Math.round(Number(value))
  return Number.isFinite(number) ? Math.min(max, Math.max(min, number)) : fallback
}

function resync() {
  const latest = clone(store.settings)
  if (!latest || !Object.keys(latest).length) return
  for (const key of Object.keys(latest)) {
    if (key in form) form[key] = clone(latest[key])
  }
}

async function save() {
  const current = store.settings || {}
  const patch = clone(form)
  delete patch.version
  if (!patch.zcodeExe || !String(patch.zcodeExe).trim()) patch.zcodeExe = null
  patch.pollIntervalMinutes = clampNumber(form.pollIntervalMinutes, current.pollIntervalMinutes ?? 5, 1, 120)
  patch.lowQuotaThresholdPct = clampNumber(form.lowQuotaThresholdPct, current.lowQuotaThresholdPct ?? 20, 1, 99)
  patch.notifyCooldownMinutes = clampNumber(form.notifyCooldownMinutes, current.notifyCooldownMinutes ?? 60, 1, 1440)
  if (!String(patch.clientAppVersion || '').trim()) patch.clientAppVersion = current.clientAppVersion
  if (await store.saveSettings(patch)) resync()
}

async function browseZcode() {
  const picked = await store.run('zcode_pick_path', {}, t('act.pickPath'))
  if (!picked?.picked) return
  const next = await store.run('zcode_set_path', { path: picked.path }, t('set.saveWindow'))
  if (!next) return
  store.settings = next
  form.zcodeExe = next.zcodeExe
  store.toast('ok', t('toast.zcodePathSaved'), next.zcodeExe)
}

async function launchZcode() {
  const exe = await store.run('launch_zcode', {}, t('set.launchZcode'))
  if (exe) store.toast('ok', t('toast.zcodeLaunched'), exe)
}

const versionText = computed(() => {
  const version = store.version
  if (!version) return t('set.versionPending')
  if (version.error) return t('set.versionError', { error: version.error })
  if (!version.latest) return t('set.versionUnknown')
  return version.behind
    ? t('set.versionBehind', { reported: version.reported, latest: version.latest })
    : t('set.versionLatest', { reported: version.reported, latest: version.latest })
})

async function buddyImport() {
  const r = await store.run('buddy_import', { dir: buddyDir.value.trim() || undefined }, t('set.buddyImport'))
  if (r) {
    store.toast('ok', t('toast.buddyImported'), t('toast.buddyImportedBody', { accounts: r.imported, days: r.dailyAdded }))
    await store.loadOverview()
  }
}

const openDataDir = () => call('open_data_dir').catch((e) => store.toast('bad', t('toast.openFailed'), String(e?.message || e)))
const THEME_OPTIONS = [
  { value: 'dark', key: 'set.themeDark' },
  { value: 'light', key: 'set.themeLight' },
  { value: 'system', key: 'set.themeSystem' },
]
const TABS = [
  { id: 'window', key: 'set.window', icon: SlidersHorizontal },
  { id: 'quota', key: 'set.quota', icon: Bell },
  { id: 'activity', key: 'set.activity', icon: Gift },
  { id: 'data', key: 'set.data', icon: Database },
]
</script>

<template>
  <div>
    <!-- 顶部紧凑分组切换栏 + 统一保存按钮 -->
    <div class="set-tabs">
      <button
        v-for="tab in TABS"
        :key="tab.id"
        class="set-tab"
        :class="{ active: activeTab === tab.id }"
        @click="activeTab = tab.id"
      >
        <component :is="tab.icon" :size="14" />{{ t(tab.key) }}
      </button>
      <span class="spacer"></span>
      <button v-if="dirty" class="btn sm primary" :disabled="store.busy.settings_update" @click="save">
        <Save :size="12" />{{ t('common.save') }}
      </button>
    </div>

    <!-- 分组一：切换与窗口（外观 / 透明度 / 路径） -->
    <div v-if="activeTab === 'window'" class="card set-group">
      <div class="set-row">
        <div>{{ t('set.theme') }}</div>
        <div class="seg">
          <button v-for="item in THEME_OPTIONS" :key="item.value" :class="{ active: form.theme === item.value }" @click="setTheme(item.value)">
            {{ t(item.key) }}
          </button>
        </div>
      </div>
      <div class="set-row">
        <div>{{ t('set.language') }}<div class="small muted">{{ t('set.languageHint') }}</div></div>
        <div class="seg">
          <button v-for="item in LANGUAGE_OPTIONS" :key="item.value" :class="{ active: (form.language || 'system') === item.value }" @click="setLanguage(item.value)">
            {{ t(item.key) }}
          </button>
        </div>
      </div>
      <div class="set-row">
        <div>{{ t('set.transparency') }}<div class="small muted">{{ t('set.transparencyHint') }}</div></div>
        <div class="row" style="gap:10px">
          <input
            type="range"
            min="0"
            max="30"
            step="1"
            :value="form.transparency ?? 0"
            style="width:160px"
            @input="previewTransparency"
            @change="commitTransparency"
          />
          <span class="num small muted" style="width:42px;text-align:right">{{ Math.round(form.transparency ?? 0) }}%</span>
        </div>
      </div>
      <div class="set-row"><div>{{ t('set.hotSwitch') }}<div class="small muted">{{ t('set.hotSwitchHint') }}</div></div><button class="switch" :class="{ on: form.hotSwitch }" @click="toggleField('hotSwitch')"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.launchAfter') }}</div><button class="switch" :class="{ on: form.launchAfterSwitch }" @click="toggleField('launchAfterSwitch')"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.closeToTray') }}<div class="small muted">{{ t('set.closeToTrayHint') }}</div></div><button class="switch" :class="{ on: form.closeToTray }" @click="toggleField('closeToTray')"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.autostart') }}<div class="small muted">{{ t('set.autostartHint') }}</div></div><button class="switch" :class="{ on: autostart }" @click="toggleAutostart"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.autoCapture') }}<div class="small muted">{{ t('set.autoCaptureHint') }}</div></div><button class="switch" :class="{ on: form.autoCaptureLoginState }" @click="toggleField('autoCaptureLoginState')"><i></i></button></div>
      <div class="set-row">
        <div>{{ t('set.zcodeExe') }}<div class="small muted">{{ t('set.zcodeExeHint', { path: store.appInfo?.zcodeExe || t('set.zcodeExeAuto') }) }}</div></div>
        <div class="row" style="gap:6px">
          <input class="input" v-model="form.zcodeExe" :placeholder="t('set.zcodeExeAuto')" style="width:220px" @keydown.enter="save" />
          <button class="btn" :disabled="store.busy.zcode_pick_path" @click="browseZcode"><FolderOpen :size="13" />{{ t('set.browse') }}</button>
          <button class="btn" :disabled="store.busy.launch_zcode" @click="launchZcode"><Rocket :size="13" />{{ t('set.launchZcode') }}</button>
        </div>
      </div>
    </div>

    <!-- 分组二：额度与提醒 -->
    <div v-else-if="activeTab === 'quota'" class="card set-group">
      <div class="set-row"><div>{{ t('set.autoPoll') }}<div class="small muted">{{ t('set.autoPollHint') }}</div></div><button class="switch" :class="{ on: form.autoPoll }" @click="toggleField('autoPoll')"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.pollInterval') }}<div class="small muted">{{ t('set.pollIntervalHint') }}</div></div><input class="input" type="number" min="1" max="120" v-model.number="form.pollIntervalMinutes" style="width:96px" @keydown.enter="save" /></div>
      <div class="set-row"><div>{{ t('set.notifications') }}<div class="small muted">{{ t('set.notificationsHint') }}</div></div><button class="switch" :class="{ on: form.notificationsEnabled }" @click="toggleField('notificationsEnabled')"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.lowThreshold') }}<div class="small muted">{{ t('set.lowThresholdHint') }}</div></div><input class="input" type="number" min="1" max="99" v-model.number="form.lowQuotaThresholdPct" style="width:96px" @keydown.enter="save" /></div>
      <div class="set-row"><div>{{ t('set.cooldown') }}</div><input class="input" type="number" min="1" v-model.number="form.notifyCooldownMinutes" style="width:96px" @keydown.enter="save" /></div>
    </div>

    <!-- 分组三：活动与领取 -->
    <div v-else-if="activeTab === 'activity'" class="card set-group">
      <div class="set-row"><div>{{ t('set.activityProbe') }}<div class="small muted">{{ t('set.activityProbeHint') }}</div></div><button class="switch" :class="{ on: form.activityProbe }" @click="toggleField('activityProbe')"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.autoClaim') }}<div class="small muted">{{ t('set.autoClaimHint') }}</div></div><button class="switch" :class="{ on: form.autoClaim }" @click="toggleField('autoClaim')"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.claimAtEffective') }}<div class="small muted">{{ t('set.claimAtEffectiveHint') }}</div></div><button class="switch" :class="{ on: form.claimAtEffective }" @click="toggleField('claimAtEffective')"><i></i></button></div>
      <div class="set-row">
        <div>{{ t('set.appVersion') }}<div class="small muted">{{ t('set.appVersionHint', { v: form.clientAppVersion }) }}</div></div>
        <input class="input" v-model="form.clientAppVersion" style="width:110px" @keydown.enter="save" />
      </div>
      <div class="set-row">
        <div>{{ t('set.versionCheck') }}<div class="small muted">{{ versionText }}</div></div>
        <div class="row" style="gap:6px">
          <button class="btn" :disabled="store.busy.diag_version_check" @click="store.loadVersion(true)">{{ t('set.versionRecheck') }}</button>
          <button v-if="store.version?.behind" class="btn primary" :disabled="store.busy.settings_update" @click="store.adoptLatestVersion">{{ t('set.versionAdopt') }}</button>
        </div>
      </div>
    </div>

    <!-- 分组四：数据与备份 -->
    <div v-else class="card set-group">
      <div class="set-row">
        <div>{{ t('set.backup') }}<div class="small muted">{{ t('set.exportHint') }}</div></div>
        <div class="row" style="gap:6px">
          <button class="btn" :disabled="store.busy.backup_pick_path || store.busy.backup_export" @click="store.exportBackup(null)"><Download :size="13" />{{ t('set.export') }}</button>
          <button class="btn" @click="openDataDir"><FolderOpen :size="13" />{{ t('set.openDataDir') }}</button>
        </div>
      </div>
      <div class="set-row">
        <div>{{ t('set.buddyImport') }}</div>
        <div class="row" style="gap:6px">
          <input class="input" v-model="buddyDir" :placeholder="t('set.buddyDir')" style="width:280px" />
          <button class="btn" :disabled="store.busy.buddy_import" @click="buddyImport"><ArrowRightLeft :size="13" />{{ t('set.buddyImport') }}</button>
        </div>
      </div>
    </div>
  </div>
</template>
