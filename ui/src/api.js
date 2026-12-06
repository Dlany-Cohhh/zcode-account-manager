import { invoke as tauriInvoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'

export const inTauri = typeof window !== 'undefined' && !!window.__TAURI_INTERNALS__

export async function call(cmd, args = {}) {
  if (inTauri) return tauriInvoke(cmd, args)
  return mockCall(cmd, args)
}

export async function on(event, callback) {
  if (!inTauri) return () => {}
  return listen(event, callback)
}

// 浏览器预览用的只读假数据（字段与 Rust 命令输出一致，不连真实登录态）
function mockCall(cmd, args) {
  const now = Date.now()
  const item = (name, total, used) => ({
    name,
    entitlementId: 'ent-' + name,
    period: 'daily',
    total,
    used,
    remaining: total - used,
    percentUsed: (used / total) * 100,
    // 额度项的到期/重置时间：真实接口每个额度项都带
    expiresAt: now + 6 * 3600000,
  })
  const acc = (id, name, email, total, used, source) => ({
    id,
    userId: id + '0000000000',
    name,
    email,
    provider: 'zcode',
    capturedAt: now - 86400000,
    updatedAt: now - 3600000,
    lastUsedAt: now - 3600000,
    source,
    tokenStatus: 'ok',
    todayUsed: used,
    todayUsedAt: now,
    history: [],
    quota: {
      total,
      used,
      remaining: total - used,
      percentUsed: (used / total) * 100,
      plan: { tier: 'Pro', planName: 'Start Plan', expiresAt: now + 864000000 },
      items: [item('GLM-5.4', total, used)],
      isEmpty: false,
      usageSource: 'billing',
      usageObservedAt: now,
    },
  })
  const accounts = [
    acc('a1', '工作主号', 'work@example.com', 6400, 1920, 'manual'),
    acc('a2', '备用 A', 'backup-a@example.com', 5360, 3055, 'manual'),
    acc('a3', '备用 B', 'backup-b@example.com', 5460, 4805, 'login'),
  ]
  const data = {
    app_info: {
      version: '0.1.0',
      dataDir: 'C:\\Users\\demo\\AppData\\Roaming\\zcode-switch',
      storeDir: 'C:\\Users\\demo\\AppData\\Roaming\\zcode-switch\\accounts',
      credentialsFile: 'C:\\Users\\demo\\.zcode\\v2\\credentials.json',
      zcodeExe: 'C:\\Program Files\\ZCode\\ZCode.exe',
      zcodeRunning: true,
    },
    accounts_list: accounts,
    claim_preview: {
      plans: [
        {
          planId: 'plan_demo_1',
          name: 'GLM 体验礼包',
          description: '限时福利，领取后立即到账',
          priority: 9,
          grants: [
            { name: 'GLM-5.4', units: 3000000, period: 'one_time' },
            { name: 'GLM-5.3-Flash', units: 5000000, period: 'one_time' },
          ],
          effectiveAt: 0,
          campaign: { campaignId: 'demo-campaign', position: 'popup', title: '开发者日福利', body: '' },
        },
      ],
      diag: { previewEmpty: false, marketingEmpty: false, elapsedMs: 120 },
      cooling: { active: false, remainingSecs: 0 },
      note: 'effectiveAt=0 表示立即生效；null 表示上游未下发，需领取后确认',
    },
    claim_refresh: {
      plans: [
        {
          planId: 'plan_demo_1',
          name: 'GLM 体验礼包',
          description: '限时福利，领取后立即到账',
          priority: 9,
          grants: [
            { name: 'GLM-5.4', units: 3000000, period: 'one_time' },
            { name: 'GLM-5.3-Flash', units: 5000000, period: 'one_time' },
          ],
          effectiveAt: 0,
          campaign: { campaignId: 'demo-campaign', position: 'popup', title: '开发者日福利', body: '' },
        },
      ],
      diag: { previewEmpty: false, marketingEmpty: false, elapsedMs: 120 },
      cooling: { active: false, remainingSecs: 0 },
    },
    claim_current: {
      plans: [
        {
          userPlanId: 'upl_demo', planId: 'plan_demo_0', name: 'ZCODE WEEKEND BUILD',
          status: 'active', startsAt: now - 86400000, endsAt: now + 86400000,
          effectiveAt: now - 86400000,
          grants: [{ name: 'GLM-5.4', units: 3000000, period: 'daily' }],
        },
      ],
      history: [
        { accountId: 'a1', planId: 'plan_demo_0', planName: 'ZCODE WEEKEND BUILD', claimedAt: now - 86400000, effectiveAt: now - 86400000 },
      ],
      cooling: false,
    },
    claim_captcha_config: { enabled: true, region: 'cn', prefix: 'no8xfe', scene_id: '11xygtvd' },
    quota_overview: {
      fingerprint: { userId: 'a10000000000', shortId: 'a1', email: 'work@example.com', name: '工作主号', provider: 'zcode', label: '工作主号' },
      current: accounts[0],
      accounts,
      summary: { todayKey: '2026-12-04', today: 1920, allRemaining: 10380, lowCount: 1 },
      // 与后端 predict_days 的返回同构（结构体，不是裸数字）
      prediction: { days: 4.2, avgDailyUsed: 1480, sampledDays: 7 },
      lastBackupFingerprint: null,
    },
    usage_daily: {
      days: Array.from({ length: 14 }, (_, i) => {
        const d = new Date(now - (13 - i) * 86400000).toISOString().slice(0, 10)
        const total = [840, 1220, 660, 1580, 930, 1440, 1120, 760, 1380, 990, 620, 1510, 1080, 1920][i]
        return { date: d, total, accounts: { a1: total * 0.6, a2: total * 0.25, a3: total * 0.15 }, models: { 'GLM-5.4': total } }
      }),
      todayKey: '2026-12-04',
      today: 1920,
      yesterday: 1080,
      week: 8840,
    },
    settings_get: {
      version: 1,
      lowQuotaThresholdPct: 20,
      pollIntervalMinutes: 5,
      autoPoll: true,
      theme: 'dark',
      hotSwitch: true,
      autoCaptureLoginState: true,
      autoSwitch: false,
      transparency: 0,
      notificationsEnabled: true,
      notifyCooldownMinutes: 60,
      closeToTray: false,
      launchAfterSwitch: true,
      language: 'system',
      activityProbe: false,
      autoClaim: false,
      claimAtEffective: false,
      clientAppVersion: '4.1.2',
    },
  }
  // 后台探测发现的待领活动：复用上面的演示套餐，挂在另一个账号上
  data.activity_list = [{ accountId: 'a2', accountName: '备用 A', foundAt: now - 600000, plan: data.claim_refresh.plans[0] }]
  data.diag_version_check = {
    status: { reported: '4.1.2', latest: '4.1.2', behind: false, stale: false, cacheAgeSecs: 300 },
    error: null,
  }
  const mutation = {
    quota_refresh: accounts.length,
    account_switch: { switched: true, hot: true, probe: { kind: 'ok' }, syncedSnapshot: null, preservedAs: null },
    account_rollback: { ok: true },
    account_capture: accounts[0],
    account_adopt_current: { adopted: false, reason: 'mock' },
    account_rename: accounts[0],
    account_remove: null,
    settings_update: { ...data.settings_get, ...args },
    autostart_status: false,
    autostart_set: !!args.enable,
    backup_pick_path: { picked: true, path: 'C:\\Users\\demo\\' + (args.defaultName || 'zcode-switch-backup.zbak') },
    backup_export: { count: args.ids ? args.ids.length : 3, path: args.path },
    zcode_pick_path: { picked: true, path: 'C:\\Program Files\\ZCode\\ZCode.exe' },
    zcode_set_path: { ...data.settings_get, zcodeExe: args.path },
    launch_zcode: 'C:\\Program Files\\ZCode\\ZCode.exe',
    buddy_import: { imported: 0, skipped: 0, dailyAdded: 0 },
    login_browser_add: { account: accounts[0], updated: false, provider: 'zcode' },
    claim_start: { account: accounts[0].name, plan: 'GLM 体验礼包', planId: 'plan_demo_1', accountId: accounts[0].id },
    claim_captcha_submit: {
      ok: true, accountId: 'a1', accountName: accounts[0].name,
      planId: 'plan_demo_1', planName: 'GLM 体验礼包', effectiveAt: 0,
    },
    claim_cancel: null,
    activity_tip_clear: true,
    diag_export: { picked: true, path: 'C:\\Users\\demo\\zcode-switch-diagnostics.json' },
    window_minimize: null, window_toggle_maximize: false, window_close: null,
    open_data_dir: null, open_external: null, tray_refresh_language: true,
  }
  if (cmd in data) return Promise.resolve(structuredClone(data[cmd]))
  if (cmd in mutation) return Promise.resolve(structuredClone(mutation[cmd]))
  // 仅浏览器预览（无 Tauri）会走到这里；措辞保持中性，不属产品文案
  return Promise.reject(new Error(`not available in browser preview: ${cmd}`))
}
