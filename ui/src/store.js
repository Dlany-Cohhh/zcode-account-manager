import { defineStore } from 'pinia'
import { call, inTauri, on } from './api'
import { applyLanguage, formatTime, t } from './i18n'

/// 自动轮询定时器。模块级即可：定时器 id 不需要响应式，放进 state 反而会被 Vue 代理。
let pollTimer = 0
/// 本地登录态过期巡检定时器（零网络流量，每 10 分钟检查一次本地 JWT 过期时间）
let sessionTimer = 0
const SESSION_CHECK_INTERVAL_MS = 10 * 60_000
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
    claim: null,
    claimCurrent: null,
    /// 后台探测 / 手动刷新发现的待领活动（全部账号）；仪表盘只展示当前账号以外的
    activities: [],
    /// 版本诊断：上报的客户端版本 vs 官方最新（活动按版本下发，落后可能刷不出活动）
    version: null,
    /// 人机验证浮层：null 表示未开启；`{ planId, planName, accountName }` 表示等待用户验证
    captcha: null,
    /// 一键领取全部账号的串行队列（逐一触发官方验证浮层，不并发叠弹窗）
    claimQueue: [],
    claimQueueTotal: 0,
    claimQueueDone: 0,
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
        this.loadUsage(), this.loadClaim(), this.loadClaimCurrent(),
        this.loadActivities(), this.loadVersion(false),
      ])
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
      return true
    },
    /// 扫描全部已存账号的可领活动，并按顺序逐个发起领取（每笔仍走官方人机验证浮层）。
    async claimAllAccounts() {
      const result = await this.run('claim_refresh_all', { force: true }, t('act.claimAll'))
      if (!result) return
      await Promise.allSettled([this.loadClaim(), this.loadActivities()])
      const items = Array.isArray(result.items) ? result.items : []
      if (!items.length) {
        this.toast('info', t('claim.allEmptyTitle'), t('claim.allEmptyBody', { n: result.scanned ?? 0 }))
        return
      }
      this.claimQueue = items.slice()
      this.claimQueueTotal = items.length
      this.claimQueueDone = 0
      this.toast('info', t('claim.queueStartTitle'), t('claim.queueStartBody', { n: items.length }))
      await this.nextQueuedClaim()
    },
    async nextQueuedClaim() {
      while (this.claimQueue.length) {
        const next = this.claimQueue.shift()
        const started = await this.startClaim(next.plan, { id: next.accountId, name: next.accountName })
        if (started) return
        this.claimQueueDone += 1
      }
      if (this.claimQueueTotal > 0) {
        const total = this.claimQueueTotal
        this.claimQueueTotal = 0
        this.claimQueueDone = 0
        this.toast('ok', t('claim.queueDoneTitle'), t('claim.queueDoneBody', { n: total }))
      }
    },
    /// 快捷开关全账号自动领取（开启时同步打开后台探测，避免只开一个开关不生效）
    async toggleAutoClaim() {
      const next = !this.settings?.autoClaim
      const patch = next ? { activityProbe: true, autoClaim: true } : { autoClaim: false }
      if (await this.saveSettings(patch)) {
        this.toast('ok', next ? t('claim.autoOn') : t('claim.autoOff'), next ? t('claim.autoOnBody') : '')
      }
    },
    /// 关闭验证浮层（用户手动取消时同时清空批量队列，不再继续弹窗）
    closeCaptcha() {
      this.captcha = null
      if (this.claimQueue.length || this.claimQueueTotal) {
        this.claimQueue = []
        this.claimQueueTotal = 0
        this.claimQueueDone = 0
      }
    },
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
      if (this.claimQueueTotal > 0) {
        this.claimQueueDone += 1
        if (this.claimQueue.length) {
          setTimeout(() => this.nextQueuedClaim(), 600)
        } else {
          const total = this.claimQueueTotal
          this.claimQueueTotal = 0
          this.claimQueueDone = 0
          this.toast('ok', t('claim.queueDoneTitle'), t('claim.queueDoneBody', { n: total }))
        }
      }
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
      this.notifySessionExpiry()
    },
    /// 检查已存账号的登录态：发现已过期、异常或即将过期时按通知冷却弹出提醒。
    notifySessionExpiry() {
      const settings = this.settings
      if (!settings?.notificationsEnabled || !this.accounts.length) return
      const cooldown = Math.max(1, Number(settings.notifyCooldownMinutes) || 60) * 60_000
      const expired = []
      const expiring = []
      for (const account of this.accounts) {
        const status = account.sessionHealth?.status
        if (status === 'expired' || status === 'invalid') {
          if (passCooldown(`session:bad:${account.id}`, cooldown)) expired.push(account.name)
        } else if (status === 'expiring') {
          if (passCooldown(`session:soon:${account.id}`, cooldown)) expiring.push(account.name)
        }
      }
      const goAccounts = [{ label: t('toast.sessionGoAccounts'), action: () => { window.location.hash = '#/accounts' } }]
      if (expired.length) {
        this.toast('bad', t('toast.sessionExpiredTitle'), t('toast.sessionExpiredBody', { names: expired.join(' / ') }), goAccounts)
      }
      if (expiring.length) {
        this.toast('info', t('toast.sessionExpiringTitle'), t('toast.sessionExpiringBody', { names: expiring.join(' / ') }), goAccounts)
      }
    },
    /// 手动立即检测全部已存账号的登录态（本地只读解密 + JWT 过期校验，零网络请求）。
    async checkSessions() {
      const result = await this.run('account_check_sessions', {}, t('act.checkSessions'))
      if (!result) return null
      await this.loadOverview()
      const items = result.accounts || []
      const badNames = items
        .filter((a) => a.sessionHealth?.status === 'expired' || a.sessionHealth?.status === 'invalid')
        .map((a) => a.name)
      const soonNames = items
        .filter((a) => a.sessionHealth?.status === 'expiring')
        .map((a) => a.name)
      if (badNames.length) {
        this.toast('bad', t('toast.sessionCheckBadTitle', { n: badNames.length }), t('toast.sessionCheckBadBody', { names: badNames.join(' / ') }))
      } else if (soonNames.length) {
        this.toast('info', t('toast.sessionCheckSoonTitle', { n: soonNames.length }), t('toast.sessionCheckSoonBody', { names: soonNames.join(' / ') }))
      } else {
        this.toast('ok', t('toast.sessionCheckOkTitle'), t('toast.sessionCheckOkBody', { n: result.checked ?? this.accounts.length }))
      }
      return result
    },
    /// 扫码/浏览器登录添加或刷新账号：共用入口，供账号页按钮与过期卡片「重新登录」使用。
    async loginBrowserAdd() {
      const ok = await this.ask({ title: t('dialog.loginTitle'), body: t('dialog.loginBody'), confirmText: t('dialog.loginConfirm') })
      if (!ok) return null
      const r = await this.run('login_browser_add', {}, t('act.browserLogin'))
      if (!r) return null
      const name = r.account?.name || r.account?.email || ''
      this.toast('ok', t('toast.loginDone'), name || t('toast.loginNoNew'))
      await this.loadOverview()
      if (r.account?.id) this.refreshAccount(r.account.id)
      return r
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
    /// 按设置重排自动轮询：关掉就停；开着就每「轮询间隔」分钟在后台刷新一次。
    /// 后台刷新不弹「已调度」提示，结果同样走 quota:updated / quota:error 事件。
    armPolling() {
      clearInterval(pollTimer)
      pollTimer = 0
      clearInterval(sessionTimer)
      sessionTimer = 0
      if (inTauri) {
        sessionTimer = setInterval(() => {
          this.loadOverview().catch(() => {})
        }, SESSION_CHECK_INTERVAL_MS)
      }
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
    subscribeEvents() {
      if (this.listenersReady) return
      this.listenersReady = true
      on('quota:updated', (e) => this.onQuotaUpdated(e.payload))
      on('quota:error', (e) => this.onQuotaError(e.payload))
      on('app:error', (e) => this.onAppError(e.payload))
      on('account:switched', () => this.loadOverview())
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
  },
})
