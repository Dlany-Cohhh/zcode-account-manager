<script setup>
import { computed } from 'vue'
import { t } from '../i18n'
const props = defineProps({ status: { type: String, default: '' } })
const kind = computed(() => {
  const s = (props.status || '').toLowerCase()
  if (['active', 'ok', 'ready', 'running'].includes(s)) return 'on'
  if (['cooling', 'standby', 'pending', 'paused', 'expiring'].includes(s)) return 'warn'
  if (['exhausted', 'revoked', 'expired', 'invalid', 'error', 'disabled'].includes(s)) return 'off'
  return ''
})
// 上游状态是英文枚举：有译名就用译名，没有就原样透出，别硬翻成中文
const label = computed(() => {
  const s = (props.status || '').toLowerCase()
  const key = `status.${s}`
  const translated = s ? t(key) : ''
  if (translated !== key) return translated
  const passthrough = { active: 'Active', ok: 'Active', ready: 'Ready', cooling: 'Cooling', standby: 'Standby', expiring: 'Expiring', exhausted: 'Exhausted', revoked: 'Revoked', expired: 'Expired', invalid: 'Invalid', disabled: 'Disabled' }
  return passthrough[s] || props.status || t('status.unknown')
})
</script>

<template>
  <span class="status-pill" :class="kind">
    <i class="dot" :class="kind"></i>{{ label }}
  </span>
</template>
