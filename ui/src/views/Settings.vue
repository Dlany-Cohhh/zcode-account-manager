<script setup>
import { reactive, ref, watch, onMounted, computed } from 'vue'
import { FolderOpen, Download, Rocket, ArrowRightLeft } from 'lucide-vue-next'
import { useAppStore } from '../store'
import { call } from '../api'
import { LANGUAGE_OPTIONS, applyLanguage, t } from '../i18n'
const store = useAppStore()
// Vue 的 reactive 是 Proxy，structuredClone 会抛 DataCloneError（表单会一直是空的），
// 设置里的值都是纯 JSON 标量，统一用 JSON 深拷贝即可。
const clone = (value) => JSON.parse(JSON.stringify(value ?? {}))
// 初始就带上 gateway 占位对象：settings 尚未返回时模板里的 form.gateway.xxx 不能是 undefined
const form = reactive({ gateway: {} })
// 上一次服务器返回的设置，用来分辨表单里哪些字段是用户还没保存的草稿
let saved = ''
watch(() => store.settings, (s) => {
  if (!s) return
  const incoming = clone(s)
  if (!saved) {
    // 首次：整份铺进表单
    Object.assign(form, incoming)
  } else {
    const previous = JSON.parse(saved)
    // 没改过的字段跟着服务器走；改过还没保存的保留草稿——
    // 否则切个语言就会把没保存的主题/阈值选择一起冲掉
    for (const key of Object.keys(incoming)) {
      if (JSON.stringify(form[key]) === JSON.stringify(previous[key])) form[key] = incoming[key]
    }
  }
  if (!form.gateway) form.gateway = {}
  saved = JSON.stringify(incoming)
}, { immediate: true, deep: true })
const buddyDir = ref('')
// 开机自启的真实来源是注册表，不是 settings，所以单独维护并在挂载时读回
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

// 语言切换要即时可见：先 applyLanguage 重渲染，再落盘（下次启动读回），最后重建原生托盘菜单
async function setLanguage(value) {
  applyLanguage(value)
  form.language = value
  if (!(await store.saveSettings({ language: value }))) return
  try { await call('tray_refresh_language') } catch { /* 托盘未创建时忽略 */ }
}

/// 数字输入框的兜底：清空/非数字时沿用已保存的值，超出范围则截到范围内（取整）
function clampNumber(value, fallback, min, max) {
  const number = Math.round(Number(value))
  return Number.isFinite(number) ? Math.min(max, Math.max(min, number)) : fallback
}

/// 保存成功后把服务器（可能做过规范化）的值回填到刚保存的那一块；没保存的草稿不动
function resync(section) {
  const latest = clone(store.settings)
  if (!latest || !Object.keys(latest).length) return
  if (section === 'gateway') {
    Object.assign(form.gateway, latest.gateway)
    return
  }
  for (const key of Object.keys(latest)) {
    if (key !== 'gateway' && key in form) form[key] = clone(latest[key])
  }
}

async function save(section) {
  if (section === 'gateway') {
    if (await store.saveSettings({ gateway: clone(form.gateway) })) resync('gateway')
    return
  }
  const current = store.settings || {}
  // 界面/额度设置整块保存，但要剔除 gateway：它有自己的保存按钮，避免这里误覆盖
  const patch = clone(form)
  delete patch.gateway
  // 版本号由后端固定，不随表单提交
  delete patch.version
  // 空串会让「自动探测」失效（被当成一个非法路径），统一归一成 null
  if (!patch.zcodeExe || !String(patch.zcodeExe).trim()) patch.zcodeExe = null
  // 后端对非法取值会整次拒绝：先把数字框归一，避免清空一个框就整份保存失败
  patch.pollIntervalMinutes = clampNumber(form.pollIntervalMinutes, current.pollIntervalMinutes ?? 5, 1, 120)
  patch.lowQuotaThresholdPct = clampNumber(form.lowQuotaThresholdPct, current.lowQuotaThresholdPct ?? 20, 1, 99)
  patch.notifyCooldownMinutes = clampNumber(form.notifyCooldownMinutes, current.notifyCooldownMinutes ?? 60, 1, 1440)
  if (!String(patch.clientAppVersion || '').trim()) patch.clientAppVersion = current.clientAppVersion
  if (await store.saveSettings(patch)) resync('all')
}
/// 系统文件对话框选 ZCode.exe：选中即保存，表单同步显示新路径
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
// 版本诊断的一句话结论：没查过 / 没拿到官方版本 / 落后 / 已是最新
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
</script>

<template>
  <div>
    <div class="card set-group">
      <h2>{{ t('set.quota') }}</h2>
      <div class="set-row"><div>{{ t('set.pollInterval') }}<div class="small muted">{{ t('set.pollIntervalHint') }}</div></div><input class="input" type="number" min="1" max="120" v-model.number="form.pollIntervalMinutes" style="width:100px" /></div>
      <div class="set-row"><div>{{ t('set.lowThreshold') }}<div class="small muted">{{ t('set.lowThresholdHint') }}</div></div><input class="input" type="number" min="1" max="99" v-model.number="form.lowQuotaThresholdPct" style="width:100px" /></div>
      <div class="set-row"><div>{{ t('set.autoPoll') }}<div class="small muted">{{ t('set.autoPollHint') }}</div></div><button class="switch" :class="{ on: form.autoPoll }" @click="form.autoPoll = !form.autoPoll"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.notifications') }}<div class="small muted">{{ t('set.notificationsHint') }}</div></div><button class="switch" :class="{ on: form.notificationsEnabled }" @click="form.notificationsEnabled = !form.notificationsEnabled"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.cooldown') }}</div><input class="input" type="number" min="1" v-model.number="form.notifyCooldownMinutes" style="width:100px" /></div>
      <!-- 尚未实现的能力如实禁用：可点但无效的开关比没有更糟 -->
      <div class="set-row"><div>{{ t('set.autoSwitch') }}<div class="small muted">{{ t('set.autoSwitchHint') }}</div></div><button class="switch" :class="{ on: form.autoSwitch }" disabled><i></i></button></div>
      <div class="row" style="margin-top:12px"><button class="btn primary" :disabled="store.busy.settings_update" @click="save()">{{ t('set.saveQuota') }}</button></div>
    </div>

    <!-- 三个开关都默认关：后台探测会定时打上游，自动领取会替用户发起写操作 -->
    <div class="card set-group">
      <h2>{{ t('set.activity') }}</h2>
      <div class="set-row"><div>{{ t('set.activityProbe') }}<div class="small muted">{{ t('set.activityProbeHint') }}</div></div><button class="switch" :class="{ on: form.activityProbe }" @click="form.activityProbe = !form.activityProbe"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.autoClaim') }}<div class="small muted">{{ t('set.autoClaimHint') }}</div></div><button class="switch" :class="{ on: form.autoClaim }" @click="form.autoClaim = !form.autoClaim"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.claimAtEffective') }}<div class="small muted">{{ t('set.claimAtEffectiveHint') }}</div></div><button class="switch" :class="{ on: form.claimAtEffective }" @click="form.claimAtEffective = !form.claimAtEffective"><i></i></button></div>
      <!-- 活动按客户端版本下发：身份头版本落后是「刷不出活动」的常见原因，这里直接给结论和一键更新 -->
      <div class="set-row"><div>{{ t('set.versionCheck') }}<div class="small muted">{{ versionText }}</div></div>
        <div class="row" style="gap:6px">
          <button class="btn" :disabled="store.busy.diag_version_check" @click="store.loadVersion(true)">{{ t('set.versionRecheck') }}</button>
          <button v-if="store.version?.behind" class="btn primary" :disabled="store.busy.settings_update" @click="store.adoptLatestVersion">{{ t('set.versionAdopt') }}</button>
        </div>
      </div>
      <div class="row" style="margin-top:12px"><button class="btn primary" :disabled="store.busy.settings_update" @click="save()">{{ t('set.saveActivity') }}</button></div>
    </div>

    <div class="card set-group">
      <h2>{{ t('set.window') }}</h2>
      <div class="set-row"><div>{{ t('set.hotSwitch') }}<div class="small muted">{{ t('set.hotSwitchHint') }}</div></div><button class="switch" :class="{ on: form.hotSwitch }" @click="form.hotSwitch = !form.hotSwitch"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.launchAfter') }}</div><button class="switch" :class="{ on: form.launchAfterSwitch }" @click="form.launchAfterSwitch = !form.launchAfterSwitch"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.closeToTray') }}<div class="small muted">{{ t('set.closeToTrayHint') }}</div></div><button class="switch" :class="{ on: form.closeToTray }" @click="form.closeToTray = !form.closeToTray"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.autostart') }}<div class="small muted">{{ t('set.autostartHint') }}</div></div><button class="switch" :class="{ on: autostart }" @click="toggleAutostart"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.autoCapture') }}<div class="small muted">{{ t('set.autoCaptureHint') }}</div></div><button class="switch" :class="{ on: form.autoCaptureLoginState }" @click="form.autoCaptureLoginState = !form.autoCaptureLoginState"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.theme') }}</div><div class="row"><button v-for="item in THEME_OPTIONS" :key="item.value" class="btn sm" :class="form.theme === item.value ? 'primary' : ''" @click="form.theme = item.value">{{ t(item.key) }}</button></div></div>
      <div class="set-row"><div>{{ t('set.language') }}<div class="small muted">{{ t('set.languageHint') }}</div></div><div class="row"><button v-for="item in LANGUAGE_OPTIONS" :key="item.value" class="btn sm" :class="(form.language || 'system') === item.value ? 'primary' : ''" @click="setLanguage(item.value)">{{ t(item.key) }}</button></div></div>
      <div class="set-row"><div>{{ t('set.transparency') }}<div class="small muted">{{ t('set.transparencyHint') }}</div></div><input type="range" min="0" max="30" v-model.number="form.transparency" disabled style="width:180px" /></div>
      <div class="set-row"><div>{{ t('set.appVersion') }}<div class="small muted">{{ t('set.appVersionHint', { v: form.clientAppVersion }) }}</div></div><input class="input" v-model="form.clientAppVersion" style="width:120px" /></div>
      <div class="set-row"><div>{{ t('set.zcodeExe') }}<div class="small muted">{{ t('set.zcodeExeHint', { path: store.appInfo?.zcodeExe || t('set.zcodeExeAuto') }) }}</div></div>
        <div class="row" style="gap:6px">
          <input class="input" v-model="form.zcodeExe" :placeholder="t('set.zcodeExeAuto')" style="width:240px" />
          <button class="btn" :disabled="store.busy.zcode_pick_path" @click="browseZcode"><FolderOpen :size="13" />{{ t('set.browse') }}</button>
          <button class="btn" :disabled="store.busy.launch_zcode" @click="launchZcode"><Rocket :size="13" />{{ t('set.launchZcode') }}</button>
        </div>
      </div>
      <div class="row" style="margin-top:12px"><button class="btn primary" :disabled="store.busy.settings_update" @click="save()">{{ t('set.saveWindow') }}</button></div>
    </div>

    <div class="card set-group">
      <h2>{{ t('set.gateway') }}</h2>
      <div class="set-row"><div>{{ t('set.rootDir') }}<div class="small muted">{{ t('set.rootDirHint') }}</div></div><input class="input" v-model="form.gateway.rootDir" style="width:300px" /></div>
      <div class="set-row"><div>{{ t('set.adminPassword') }}<div class="small muted">{{ t('set.adminPasswordHint') }}</div></div><input class="input" type="password" v-model="form.gateway.adminPassword" style="width:220px" /></div>
      <div class="set-row"><div>{{ t('set.gatewayKey') }}<div class="small muted">{{ t('set.gatewayKeyHint') }}</div></div><input class="input" type="password" v-model="form.gateway.gatewayKey" style="width:220px" /></div>
      <div class="set-row"><div>{{ t('set.syncOnSwitch') }}<div class="small muted">{{ t('set.syncOnSwitchHint') }}</div></div><button class="switch" :class="{ on: form.gateway.syncOnSwitch }" @click="form.gateway.syncOnSwitch = !form.gateway.syncOnSwitch"><i></i></button></div>
      <div class="set-row"><div>{{ t('set.gatewayAutoStart') }}<div class="small muted">{{ t('set.gatewayAutoStartHint') }}</div></div><button class="switch" :class="{ on: form.gateway.autoStart }" @click="form.gateway.autoStart = !form.gateway.autoStart"><i></i></button></div>
      <div class="row" style="margin-top:12px"><button class="btn primary" :disabled="store.busy.settings_update" @click="save('gateway')">{{ t('set.saveGateway') }}</button><button class="btn" @click="openDataDir"><FolderOpen :size="13" />{{ t('set.openDataDir') }}</button></div>
    </div>

    <div class="card set-group">
      <h2>{{ t('set.data') }}</h2>
      <!-- 备份只导出不导入：位置走系统「另存为」，口令在弹出的对话框里输 -->
      <div class="set-row"><div>{{ t('set.backup') }}<div class="small muted">{{ t('set.exportHint') }}</div></div><button class="btn" :disabled="store.busy.backup_pick_path || store.busy.backup_export" @click="store.exportBackup(null)"><Download :size="13" />{{ t('set.export') }}</button></div>
      <div class="set-row"><div>{{ t('set.buddyImport') }}</div><div class="row" style="gap:6px"><input class="input" v-model="buddyDir" :placeholder="t('set.buddyDir')" style="width:300px" /><button class="btn" :disabled="store.busy.buddy_import" @click="buddyImport"><ArrowRightLeft :size="13" />{{ t('set.buddyImport') }}</button></div></div>
    </div>
  </div>
</template>
