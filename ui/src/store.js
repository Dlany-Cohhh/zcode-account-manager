import { defineStore } from 'pinia'
import { call, inTauri, on } from './api'
import { applyLanguage, formatTime, t } from './i18n'

/// 自动轮询定时器。模块级即可：定时器 id 不需要响应式，放进 state 反而会被 Vue 代理。
let pollTimer = 0
/// 「启动时自动拉起网关」每次启动只尝试一次
let gatewayAutostartTried = false
/// 提醒去重记录（key → 上次提醒的时间戳），存 localStorage 以跨重启生效
const NOTIFY_MARKS_KEY = 'zcode-switch.notify-marks'

function readNotifyMarks() {
  try {
    const parsed = JSON.parse(localStorage.getItem(NOTIFY_MARKS_KEY) || '{}')
    return parsed && typeof parsed === 'object' ? parsed : {}
  } catch {
    // 存储里是坏数据：当作从没提醒过
    return {}
  }
}

/// 冷却去重：`key` 在 `cooldownMs` 内提醒过就返回 false，否则记下本次时间并返回 true。
/// 存储写不进去时不去重——宁可多提醒一次，也不漏提醒。
function passCooldown(key, cooldownMs) {
  const marks = readNotifyMarks()
  const now = Date.now()
  if (now - (Number(marks[key]) || 0) < cooldownMs) return false
  try {
    localStorage.setItem(NOTIFY_MARKS_KEY, JSON.stringify({ ...marks, [key]: now }))
  } catch {
    // 写不进去只是下次不去重
  }
  return true
}

/// 剩余比例（%）：优先 remaining/total，缺 total 时退回 100-percentUsed；都没有返回 null（不编 0）。
function remainingRatio(quota) {
  if (!quota || quota.isEmpty) return null
  if (typeof quota.remaining === 'number' && typeof quota.total === 'number' && quota.total > 0) return (quota.remaining / quota.total) * 100
  if (typeof quota.percentUsed === 'number') return 100 - quota.percentUsed
  return null
}

export const useAppStore = defineStore('app', {
  state: () => ({
    appInfo: null,
    settings: null,
    overview: null,
    accounts: [],
    gateway: null,
    gatewayAccounts: [],
    /// 网关池/密钥查询失败的原因：失败不能再静默成「暂无账号」，那会让空列表看着像真空
    gatewayAccountsError: null,
    gatewayKeys: [],
    gatewayKeysError: null,
    claim: null,
    claimCurrent: null,
    /// 后台探测 / 手动刷新发现的待领活动（全部账号）；仪表盘只展示当前账号以外的
    activities: [],
    /// 版本诊断：上报的客户端版本 vs 官方最新（活动按版本下发，落后可能刷不出活动）
    version: null,
    /// 人机验证浮层：null 表示未开启；`{ planId, planName, accountName }` 表示等待用户验证
    captcha: null,
    gatewayUsage: null,
    gatewayDb: null,
    /// 最近一次「当前登录态已导入网关」的记录（账号卡片据此标「网关已同步」；重启后为 null = 未验证）
    gatewaySync: null,
    models: [],
    usage: null,
    busy: {},
    toasts: [],
    confirm: null,
    listenersReady: false,
  }),
  getters: {
    current: (s) => s.overview?.current || null,
    summary: (s) => s.overview?.summary || {},
    prediction: (s) => s.overview?.prediction ?? null,
    isCurrent: (s) => (id) => s.overview?.fingerprint?.shortId === id,
  },
  actions: {
    toast(kind, title, body = '', actions = []) {
      const id = Math.random().toString(36).slice(2)
      this.toasts.push({ id, kind, title, body, actions })
      if (!actions.length) setTimeout(() => this.dismiss(id), 4000)
      return id
    },
    dismiss(id) { this.toasts = this.toasts.filter((t) => t.id !== id) },
    ask(opts) {
      return new Promise((resolve) => { this.confirm = { ...opts, resolve } })
    },
    answer(value) {
      const confirm = this.confirm
      this.confirm = null
      confirm?.resolve(value)
    },
    /// 统一的命令执行入口。契约：**成功一定返回非 null，失败/防重入返回 null**。
    /// 后端返回 unit 的命令（account_remove / gateway_key_delete / gateway_stop 等）经 IPC
    /// 会变成 null，若原样透出，调用方的 `if (r !== null)` 会把「删除成功」当成失败，
    /// 表现为「点了删除却没刷新界面」。这里把 null/undefined 归一成 true，
    /// 让真值判断和 `!== null` 判断都能一致地识别成功。
    async run(cmd, args, label = '') {
      if (this.busy[cmd]) return null
      this.busy[cmd] = true
      try {
        const result = await call(cmd, args)
        return result === null || result === undefined ? true : result
      } catch (e) {
        this.toast('bad', label ? t('common.failed', { action: label }) : t('common.opFailed'), String(e?.message || e))
        return null
      } finally {
        this.busy[cmd] = false
      }
    },
    async loadAll() {
      await Promise.allSettled([
        this.loadInfo(), this.loadSettings(), this.loadOverview(),
        this.loadGateway(), this.loadUsage(), this.loadClaim(), this.loadClaimCurrent(), this.loadGatewayDb(),
        this.loadActivities(), this.loadVersion(false),
      ])
      await this.maybeAutostartGateway()
      await this.refreshIfStale()
    },
    /// 开了自动轮询、但缓存的额度已经比「轮询间隔」还旧：启动时补刷一次。
    /// 定时器从启动才开始计时，不补刷的话应用关了一夜、打开后还得干等一个间隔才见到新数。
    async refreshIfStale() {
      if (!inTauri || !this.settings?.autoPoll || !this.accounts.length) return
      const maxAgeMs = Math.max(1, Number(this.settings.pollIntervalMinutes) || 5) * 60_000
      const newest = Math.max(0, ...this.accounts.map((account) => Number(account.quotaRefreshedAt) || 0))
      if (Date.now() - newest <= maxAgeMs) return
      call('quota_refresh', { auto: true })
        .catch((e) => this.toast('bad', t('toast.pollFailed'), String(e?.message || e)))
    },
    /// 查询可领活动（双通道合并）；失败静默（活动没上线、未登录、风控冷却都不该打断首屏）
    async loadClaim(id = null, force = false) {
      try {
        this.claim = await call('claim_refresh', { id, force })
      } catch (e) {
        this.claim = { plans: [], error: String(e?.message || e) }
      }
    },
    /// 已生效/待生效套餐 + 本地领取历史（区分「没活动」与「已领取」）
    async loadClaimCurrent(id = null) {
      try { this.claimCurrent = await call('claim_current', { id }) } catch { this.claimCurrent = null }
    },
    /// 版本诊断：`force` 强制重拉官方更新日志；平时缓存新鲜就直接用
    async loadVersion(force = false) {
      const result = await this.run('diag_version_check', { force }, t('set.versionCheck'))
      if (result) this.version = { ...result.status, error: result.error || null }
      return this.version
    },
    /// 一键把身份头版本改成官方最新
    async adoptLatestVersion() {
      const latest = this.version?.latest
      if (!latest) return
      if (await this.saveSettings({ clientAppVersion: latest })) this.toast('ok', t('toast.versionAdopted'), latest)
    },
    /// 导出诊断日志：系统「另存为」→ 写脱敏后的 JSON
    async exportDiagnostics() {
      const result = await this.run('diag_export', {}, t('about.exportDiag'))
      if (result?.picked) this.toast('ok', t('toast.diagExported'), t('toast.diagExportedBody', { path: result.path }))
    },
    /// 后台探测 / 手动刷新发现的待领活动。失败静默：这只是展示性信息，活动区照常可用
    async loadActivities() {
      try { this.activities = await call('activity_list') } catch { this.activities = [] }
    },
    /// 发起领取：后端校验套餐 → 暂存上下文 → 就地弹人机验证浮层，结果走 claim://result 事件
    async startClaim(plan, account = null) {
      if (!plan?.planId) return
      // 用户已经在处理活动：托盘上的「新活动」提醒可以撤了
      call('activity_tip_clear').catch(() => {})
      const result = await this.run(
        'claim_start',
        { id: account?.id ?? null, planId: plan.planId },
        t('claim.startFail'),
      )
      if (!result) return
      this.captcha = {
        planId: plan.planId,
        planName: result.plan || plan.name || '',
        accountName: result.account || '',
      }
    },
    /// 关闭验证浮层（用户取消或后端已完成）
    closeCaptcha() { this.captcha = null },
    /// 领取结果（成功落历史、失败带语义码）；两种结果都要刷新额度与活动列表
    onClaimResult(payload) {
      if (!payload) return
      // 后端已处理完领取，验证浮层无论成败都要关：留着会挡住整个界面
      this.captcha = null
      if (payload.ok) {
        const body = payload.effectiveAt === 0 || payload.effectiveAt == null
          ? t('claim.okImmediate', { plan: payload.planName })
          : t('claim.okBody', { plan: payload.planName, time: formatTime(payload.effectiveAt, true) })
        this.toast('ok', t('claim.okTitle'), body)
      } else {
        this.toast('bad', t('claim.failTitle'), payload.message || '')
      }
      this.loadClaim()
      this.loadClaimCurrent()
      this.loadActivities()
      this.refreshQuota()
    },
    /// 后台探测发现本会话没提醒过的活动：应用内留一条可点的提示（托盘同时在闪红点）
    onActivityNew(payload) {
      this.toast('info', t('toast.activityNew'), payload?.tip || '', [{ label: t('toast.activityOpen'), action: () => this.openActivities() }])
      this.loadActivities()
    },
    /// 托盘菜单「新活动」项：窗口已被叫到前台，这里跳到活动区并重取列表（不绕过风控冷却）
    openActivities() {
      window.location.hash = '#/dashboard'
      this.loadClaim()
      this.loadClaimCurrent()
      this.loadActivities()
    },
    /// 自动领取 / 到点领取已发起：和手动领取共用验证浮层
    onAutoClaim(payload) {
      if (!payload?.planId) return
      this.captcha = {
        planId: payload.planId,
        planName: payload.plan || '',
        accountName: payload.account || '',
      }
      this.toast('info', t('toast.autoClaimStarted'),
        t('toast.autoClaimBody', { plan: payload.plan || payload.planId, account: payload.account || payload.accountId || '' }))
      this.loadActivities()
    },
    async loadInfo() { this.appInfo = await call('app_info') },
    async loadSettings() {
      this.settings = await call('settings_get')
      applyLanguage(this.settings.language)
      document.documentElement.dataset.theme = this.settings.theme === 'system'
        ? (matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark')
        : this.settings.theme
      this.armPolling()
    },
    async loadOverview() {
      this.overview = await call('quota_overview')
      this.accounts = this.overview?.accounts || []
      // 快照库为空、但本机 ZCode 已登录：自动把当前登录态存成第一个账号
      if (!this.accounts.length && this.overview?.fingerprint) await this.adoptCurrent()
    },
    /// 首次使用自动采纳当前登录账号（受设置 autoCaptureLoginState 控制，失败静默）
    async adoptCurrent() {
      try {
        const r = await call('account_adopt_current')
        if (!r?.adopted) return
        this.toast('ok', t('toast.adopted'), r.account?.name || r.account?.email || '')
        this.overview = await call('quota_overview')
        this.accounts = this.overview?.accounts || []
        // 新快照还没有额度，顺手调度一次刷新（quota:updated 事件会把结果刷回卡片）
        this.refreshAccount(r.account?.id)
      } catch { /* 采纳失败就保持空态，不打断首屏 */ }
    },
    /// 后台刷新单个账号额度，不阻塞 UI（结果走 quota:updated / quota:error 事件，由监听器提示）
    refreshAccount(id) {
      if (!id) return
      call('quota_refresh', { ids: [id] }).catch((e) => this.toast('bad', t('common.opFailed'), String(e?.message || e)))
    },
    async loadUsage() { this.usage = await call('usage_daily', { days: 30 }) },
    async loadGateway() {
      const status = await this.run('gateway_status', {}, t('act.gatewayStatus'))
      this.gateway = status
      if (status?.running) {
        await Promise.allSettled([this.loadGatewayAccounts(), this.loadGatewayKeys(), this.loadGatewayUsage()])
      }
    },
    async loadGatewayAccounts() {
      // 裸 call + allSettled 会把失败吞掉，界面显示成「暂无账号」——查询失败必须露出原因
      try { this.gatewayAccounts = (await call('gateway_accounts')) || []; this.gatewayAccountsError = null }
      catch (e) { this.gatewayAccounts = []; this.gatewayAccountsError = String(e?.message || e) }
    },
    async loadGatewayKeys() {
      try { this.gatewayKeys = (await call('gateway_keys')) || []; this.gatewayKeysError = null }
      catch (e) { this.gatewayKeys = []; this.gatewayKeysError = String(e?.message || e) }
    },
    async loadGatewayUsage() { this.gatewayUsage = await call('gateway_usage', { hours: 24 }) },
    /// 只读读网关 SQLite：网关没在运行也能看账号池/余额/领卡历史。
    /// 失败静默降级成 available:false + 原因，不弹 toast（这是展示性信息）。
    async loadGatewayDb() {
      try {
        this.gatewayDb = await call('gateway_db_snapshot')
      } catch (e) {
        this.gatewayDb = { available: false, reason: String(e?.message || e) }
      }
    },
    /// 按设置重排自动轮询：关掉就停；开着就每「轮询间隔」分钟在后台刷新一次。
    /// 后台刷新不弹「已调度」提示，结果同样走 quota:updated / quota:error 事件。
    armPolling() {
      clearInterval(pollTimer)
      pollTimer = 0
      if (!inTauri || !this.settings?.autoPoll) return
      const minutes = Math.max(1, Number(this.settings.pollIntervalMinutes) || 5)
      pollTimer = setInterval(() => {
        call('quota_refresh', { auto: true })
          .catch((e) => this.toast('bad', t('toast.pollFailed'), String(e?.message || e)))
      }, minutes * 60_000)
    },
    /// 额度刷新成功：总览与每日用量一起重取（刷新会把当日消耗落盘，用量页不重取就是旧数）；
    /// 跌破「低额度阈值」时提醒（同账号在通知冷却期内只提醒一次）
    async onQuotaUpdated(payload) {
      await Promise.all([this.loadOverview(), this.loadUsage()])
      this.notifyLowQuota(this.accounts.find((account) => account.id === payload?.accountId))
    },
    notifyLowQuota(account) {
      const settings = this.settings
      if (!account || !settings?.notificationsEnabled) return
      const ratio = remainingRatio(account.quota)
      if (ratio == null || ratio >= Number(settings.lowQuotaThresholdPct)) return
      const cooldown = Math.max(1, Number(settings.notifyCooldownMinutes) || 60) * 60_000
      if (!passCooldown(`low:${account.id}`, cooldown)) return
      this.toast('bad', t('toast.lowQuotaTitle'), t('toast.lowQuotaBody', { name: account.name, pct: Math.round(ratio) }))
    },
    /// 额度刷新失败：总览重取（Token 过期会改账号状态）并提示。
    /// 自动轮询触发的失败按「通知冷却」去重，否则一个过期账号每轮都会弹一次。
    async onQuotaError(payload) {
      await this.loadOverview()
      const account = this.accounts.find((item) => item.id === payload?.accountId)
      const name = account?.name || payload?.accountId || ''
      const message = payload?.code === 'tokenExpired'
        ? t('toast.quotaTokenExpired', { name })
        : String(payload?.message || t('common.opFailed'))
      if (payload?.auto) {
        const cooldown = Math.max(1, Number(this.settings?.notifyCooldownMinutes) || 60) * 60_000
        if (!passCooldown(`error:${payload.accountId}`, cooldown)) return
      }
      this.toast('bad', t('toast.quotaErrorTitle'), message)
    },
    /// 保存当前登录态为快照（账号页按钮与托盘「保存当前账号」共用同一个入口）
    async captureCurrent() {
      const account = await this.run('account_capture', {}, t('act.captureSnapshot'))
      if (!account) return null
      this.toast('ok', t('toast.captured'), account.name || '')
      await this.loadOverview()
      // 新快照还没有额度，后台补一次（结果走 quota:updated 事件）
      this.refreshAccount(account.id)
      return account
    },
    /// 导出加密备份（全部账号，或 `ids` 指定的账号）：系统「另存为」→ 输出口令 → 写文件。
    /// 应用只导出不导入，对话框里把「忘了口令就打不开」说在前面。
    async exportBackup(ids = null, label = '') {
      const picked = await this.run('backup_pick_path', { defaultName: label || null }, t('act.pickPath'))
      if (!picked?.picked) return
      const passphrase = await this.ask({
        title: t('dialog.exportTitle'),
        body: ids ? t('dialog.exportOneBody', { name: label }) : t('dialog.exportAllBody', { n: this.accounts.length }),
        confirmText: t('dialog.exportConfirm'),
        password: true,
      })
      if (!passphrase) return
      const result = await this.run('backup_export', { path: picked.path, passphrase, ids }, t('act.exportBackup'))
      if (result) this.toast('ok', t('toast.exported'), t('toast.exportedBody', { n: result.count, path: result.path }))
    },
    /// 外壳层（托盘菜单这类没有界面的地方）经事件报上来的错误
    onAppError(payload) {
      const title = payload?.code === 'killZcodeFailed'
        ? t('toast.killZcodeFailed')
        : payload?.code === 'launchZcodeFailed' ? t('toast.launchZcodeFailed') : t('toast.appError')
      this.toast('bad', title, payload?.message || '')
    },
    /// 把网关库里的账号转成**可切换**快照（解密 enc:v1 → ZCode 主密钥重加密）
    async importGatewayAccounts() {
      const ok = await this.ask({
        title: t('dialog.gwImportTitle'),
        body: t('dialog.gwImportBody'),
        confirmText: t('dialog.gwImportConfirm'),
      })
      if (!ok) return
      this.busy.gateway_import_accounts = true
      try {
        const r = await call('gateway_import_accounts')
        const n = r?.imported?.length || 0
        const skipped = r?.skipped?.length || 0
        this.toast('ok', t('toast.gwImported', { n }), skipped ? t('toast.gwSkipped', { n: skipped }) : '')
        await this.loadOverview()
        // 新导入的快照没有额度，后台补一次（结果走 quota:updated 事件）
        if (n) call('quota_refresh', {}).catch((e) => this.toast('bad', t('common.opFailed'), String(e?.message || e)))
      } catch (e) {
        this.toast('bad', t('toast.gwImportFailed'), String(e?.message || e))
      } finally {
        this.busy.gateway_import_accounts = false
      }
    },
    /// 后端「当前登录态已导入网关」：记下账号与时间，账号卡片据此显示同步状态
    onGatewaySynced(payload) {
      this.gatewaySync = { accountId: payload?.accountId ?? null, at: Date.now() }
      this.toast('ok', t('toast.gwSynced'), '')
    },
    subscribeEvents() {
      if (this.listenersReady) return
      this.listenersReady = true
      on('quota:updated', (e) => this.onQuotaUpdated(e.payload))
      on('quota:error', (e) => this.onQuotaError(e.payload))
      on('app:error', (e) => this.onAppError(e.payload))
      on('account:switched', () => this.loadOverview())
      on('gateway:status', () => { this.loadGateway(); this.loadGatewayDb() })
      on('gateway:accounts-changed', () => this.loadGatewayAccounts())
      // 切换/回滚后的后台同步结果：账号卡片标「网关已同步」+ toast 可感知
      on('gateway:synced', (e) => this.onGatewaySynced(e.payload))
      on('gateway:sync-failed', (e) => this.toast('bad', t('toast.gwSyncFailed'), e.payload?.message || ''))
      on('login:progress', (e) => this.toast('info', t('toast.loginProgress'), e.payload?.message || JSON.stringify(e.payload)))
      // 人机验证窗口提交后，后端把结构化结果广播给主窗口
      on('claim://result', (e) => this.onClaimResult(e.payload))
      // 后台活动探测：发现新活动 / 用户点了托盘的「新活动」项 / 自动领取已发起
      on('activity:new', (e) => this.onActivityNew(e.payload))
      on('activity:open', () => this.openActivities())
      on('claim:auto', (e) => this.onAutoClaim(e.payload))
      // 托盘菜单「刷新额度」：把窗口叫到前台并立即触发一次刷新
      on('tray:refresh', () => this.refreshQuota())
      // 托盘菜单「保存当前账号」：和账号页按钮走同一个入口
      on('tray:capture', () => this.captureCurrent())
    },
    async refreshQuota() {
      const n = await this.run('quota_refresh', {}, t('act.refreshQuota'))
      if (n !== null) this.toast('ok', t('toast.refreshScheduled', { n }), t('toast.refreshBody'))
    },
    async switchAccount(account, mode = 'hot') {
      // 网关导入的账号登录态是本应用构造的：后端写入前会按 ZCode 冷启动的判定验收、
      // 写入后回读校验、重启后回头确认 ZCode 没把凭据清掉，失败自动回滚。来源仍要说清。
      const risky = account.source === 'gateway'
      const body = [
        mode === 'hot' ? t('dialog.switchBodyHot') : t('dialog.switchBodyFull'),
        risky ? t('dialog.switchGatewayRisk') : '',
      ]
        .filter(Boolean)
        .join(' ')
      const ok = await this.ask({
        title: t('dialog.switchTitle', { name: account.name }),
        body,
        mode,
        confirmText: t('dialog.switchConfirm'),
      })
      if (!ok) return
      const result = await this.run('account_switch', { id: account.id, mode }, t('act.switchAccount'))
      if (!result) return
      if (result.alreadyActive) {
        this.toast('info', t('toast.alreadyActive'), account.name)
        await this.loadOverview()
        return
      }
      if (result.preservedAs) this.toast('info', t('toast.preservedAs', { name: result.preservedAs }), '')
      this.toast('ok', t('toast.switched', { name: account.name }),
        result.hot === false ? t('toast.switchedFallback') : t('toast.switchedHot'))
      if (result.probe?.kind === 'unknown') this.toast('info', t('toast.probeUnknown', { msg: result.probe.message || '' }), '')
      // 热切换成功时结果在顶层，回退完整切换时在 full 里
      const repaired = result.repaired ?? result.full?.repaired
      if (repaired?.length) this.toast('info', t('toast.switchRepaired', { n: repaired.length }), '')
      await this.loadOverview()
    },
    async rollback() {
      const ok = await this.ask({ title: t('dialog.rollbackTitle'), body: t('dialog.rollbackBody'), confirmText: t('dialog.rollbackConfirm') })
      if (!ok) return
      const result = await this.run('account_rollback', {}, t('act.rollback'))
      if (result) { this.toast('ok', t('toast.rolledBack'), ''); await this.loadOverview() }
    },
    /// 保存设置；返回是否成功（调用方据此把服务器规范化后的值回填进表单）
    async saveSettings(patch) {
      const next = await this.run('settings_update', { patch }, t('common.save'))
      if (!next) return false
      this.settings = next
      applyLanguage(next.language)
      document.documentElement.dataset.theme = next.theme === 'system'
        ? (matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark')
        : next.theme
      this.armPolling()
      this.toast('ok', t('toast.settingsSaved'), '')
      return true
    },
    /// 「启动时自动拉起网关」：只在应用启动后执行一次；成功不打扰，失败才提示。
    async maybeAutostartGateway() {
      if (gatewayAutostartTried || !inTauri) return
      gatewayAutostartTried = true
      if (!this.settings?.gateway?.autoStart || this.gateway?.running) return
      const status = await this.run('gateway_start', {}, t('act.gwAutoStart'))
      if (!status) return
      this.gateway = status
      await Promise.allSettled([
        this.loadGatewayAccounts(), this.loadGatewayKeys(), this.loadGatewayUsage(), this.loadGatewayDb(),
      ])
    },
    async gatewayAction(action) {
      const result = await this.run(action, {}, t('act.gwAction'))
      if (result !== null) {
        const title = {
          gateway_start: t('toast.gwStarted'),
          gateway_restart: t('toast.gwRestarted'),
          gateway_stop: t('toast.gwStopped'),
        }[action] || t('toast.done')
        this.toast('ok', title, '')
        await this.loadGateway()
      }
    },
  },
})
