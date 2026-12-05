<script setup>
// 人机验证浮层：加载官方阿里云验证码 SDK，拿到 X-Aliyun-Captcha-Verify-Param 后交给后端领取。
// 刻意做成主窗口内的浮层而不是独立 WebView：本机 WebView2 新建窗口偶发停在 about:blank（整窗纯白），
// 而主窗口已验证可用，浮层既不掉链子，也不会再出现「一个白窗口卡住没法关」。
import { onBeforeUnmount, onMounted, ref, nextTick } from 'vue'
import { call } from '../api'
import { i18n, t } from '../i18n'
import { useAppStore } from '../store'

const SDK_URL = 'https://o.alicdn.com/captcha-frontend/aliyunCaptcha/AliyunCaptcha.js'
const TRACELESS_TIMEOUT_MS = 8000

const store = useAppStore()
const holder = ref(null)
const button = ref(null)
const state = ref('preparing') // preparing | traceless | interactive | passed | error
const statusText = ref('')
const detail = ref('')
const showButton = ref(false)
const canCancel = ref(true)

let region = null
let submitting = false
let tracelessTimer = 0
let instance = null
let destroyed = false

const tone = () =>
  state.value === 'passed' ? 'ok' : state.value === 'error' ? 'err' : 'run'

function setStatus(next, text) {
  state.value = next
  statusText.value = text
}

/** 把后端抛出的错误压成一行可读文本（不泄露 token）。 */
function stripError(error) {
  const text = typeof error === 'string' ? error : error?.message || String(error)
  return text.replace(/\s+/g, ' ').slice(0, 200)
}

function interactive(reason) {
  clearTimeout(tracelessTimer)
  setStatus('interactive', t('cap.interactive'))
  showButton.value = true
  if (reason) detail.value = (typeof reason === 'string' ? reason : JSON.stringify(reason)).slice(0, 140)
  nextTick(() => button.value?.focus?.())
}

function loadSdk() {
  return new Promise((resolve, reject) => {
    if (typeof window.initAliyunCaptcha === 'function') return resolve()
    const script = document.createElement('script')
    script.src = SDK_URL
    script.onload = () => resolve()
    script.onerror = () => reject(new Error(t('cap.sdkFail')))
    document.head.appendChild(script)
  })
}

async function submit(param) {
  if (submitting || !param || !param.trim()) return
  submitting = true
  clearTimeout(tracelessTimer)
  setStatus('passed', t('cap.passed'))
  canCancel.value = false
  try {
    // 后端负责落历史、广播 claim://result；浮层由 store 在结果事件里关闭
    await call('claim_captcha_submit', { param, region })
  } catch (error) {
    submitting = false
    canCancel.value = true
    setStatus('error', t('cap.claimReqFail'))
    detail.value = stripError(error)
  }
}

function start(config) {
  try {
    instance?.destroy?.()
  } catch { /* 旧实例销毁失败不影响新实例 */ }
  instance = null
  showButton.value = false
  try {
    window.initAliyunCaptcha({
      SceneId: config.scene_id,
      mode: 'popup',
      // 验证码 SDK 只认 zh-CN / en：设置选「跟随系统」时按实际生效的语言给
      language: i18n.locale === 'en' ? 'en' : 'zh-CN',
      showErrorTip: false,
      element: holder.value,
      button: button.value,
      getInstance: (created) => {
        instance = created
        if (typeof created.startTracelessVerification === 'function') {
          created.startTracelessVerification()
          tracelessTimer = setTimeout(interactive, TRACELESS_TIMEOUT_MS)
        } else {
          interactive()
        }
      },
      success: (result) => submit(typeof result === 'string' ? result : result?.captchaVerifyParam),
      fail: (payload) => interactive(payload),
      onError: (payload) => interactive(payload),
    })
  } catch (error) {
    setStatus('error', t('cap.initFail'))
    detail.value = stripError(error)
  }
}

async function run() {
  setStatus('preparing', t('cap.preparing'))
  let config
  try {
    config = await call('claim_captcha_config')
  } catch (error) {
    setStatus('error', t('cap.cfgFail'))
    detail.value = stripError(error)
    return
  }
  if (destroyed) return
  if (!config?.enabled || !config?.scene_id) {
    setStatus('error', t('cap.cfgUnavailable'))
    detail.value = t('cap.cfgUnavailableDetail')
    return
  }
  region = config.region || null
  try {
    await loadSdk()
  } catch (error) {
    setStatus('error', error.message || t('cap.sdkFail'))
    return
  }
  if (destroyed) return
  window.AliyunCaptchaConfig = { region: config.region, prefix: config.prefix }
  setStatus('traceless', t('cap.traceless'))
  await nextTick()
  start(config)
}

function cancel() {
  if (!canCancel.value) return
  call('claim_cancel').catch(() => {})
  store.closeCaptcha()
}

function onKey(event) {
  if (event.key === 'Escape') cancel()
}

onMounted(() => {
  window.addEventListener('keydown', onKey)
  run()
})

onBeforeUnmount(() => {
  destroyed = true
  window.removeEventListener('keydown', onKey)
  clearTimeout(tracelessTimer)
  try {
    instance?.destroy?.()
  } catch { /* 卸载期销毁失败无需处理 */ }
})
</script>

<template>
  <div class="cap-mask" @click.self="cancel">
    <div class="cap-card" role="dialog" aria-modal="true">
      <div class="cap-head">
        <span class="cap-title">{{ t('cap.title') }}</span>
        <span class="spacer"></span>
        <button class="cap-close" :disabled="!canCancel" :title="t('cap.cancel')" @click="cancel">×</button>
      </div>
      <div class="cap-status">
        <span class="cap-dot" :class="{ ok: tone() === 'ok', err: tone() === 'err' }"></span>
        <span>{{ statusText }}</span>
      </div>
      <div ref="holder" class="cap-holder"></div>
      <div v-if="detail" class="cap-detail">{{ detail }}</div>
      <button
        ref="button"
        v-show="showButton"
        class="cap-btn"
        type="button"
        @click="setStatus('interactive', t('cap.inPopup'))"
      >{{ t('cap.btn') }}</button>
      <div class="cap-foot">{{ t('cap.foot') }}</div>
    </div>
  </div>
</template>

<style scoped>
.cap-mask {
  position: fixed;
  inset: 0;
  z-index: 60;
  display: flex;
  align-items: center;
  justify-content: center;
  background: var(--mask);
  backdrop-filter: blur(2px);
}
.cap-card {
  width: 400px;
  padding: 16px 18px 14px;
  border: 1px solid var(--border);
  border-radius: 14px;
  background: var(--bg-surface);
  box-shadow: 0 24px 60px rgba(0, 0, 0, 0.45);
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.cap-head { display: flex; align-items: center; gap: 8px; }
.cap-title { font-weight: 600; font-size: 14px; color: var(--text-1); }
.cap-close {
  width: 24px; height: 24px; border: 0; border-radius: 6px;
  background: transparent; color: var(--text-3); font-size: 16px; cursor: pointer;
}
.cap-close:hover:not(:disabled) { background: var(--bg-raised); color: var(--text-1); }
.cap-close:disabled { opacity: 0.4; cursor: default; }
.cap-status { display: flex; align-items: center; gap: 8px; color: var(--text-2); font-size: 13px; }
.cap-dot { width: 8px; height: 8px; border-radius: 50%; background: var(--accent); flex: none; }
.cap-dot.ok { background: var(--success); }
.cap-dot.err { background: var(--danger); }
.cap-holder { min-height: 96px; display: flex; align-items: center; justify-content: center; }
.cap-detail { color: var(--text-3); font-size: 12px; word-break: break-word; }
.cap-btn {
  height: 32px; padding: 0 14px; border-radius: 8px;
  border: 1px solid var(--border); background: var(--bg-raised); color: var(--text-1);
  cursor: pointer; align-self: flex-start; font-size: 13px;
}
.cap-btn:hover { border-color: var(--accent); color: var(--accent); }
.cap-foot { color: var(--text-3); font-size: 11px; }
</style>
