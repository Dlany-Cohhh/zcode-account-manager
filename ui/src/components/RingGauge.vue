<script setup>
import { computed } from 'vue'
import { t } from '../i18n'
const props = defineProps({ ratio: { type: Number, default: null }, size: { type: Number, default: 160 } })
const r = computed(() => props.size / 2 - 10)
const circumference = computed(() => 2 * Math.PI * r.value)
const pct = computed(() => props.ratio == null ? null : Math.max(0, Math.min(100, props.ratio)))
const color = computed(() => pct.value == null ? 'var(--text-2)' : pct.value < 20 ? 'var(--danger)' : pct.value < 50 ? 'var(--accent)' : 'var(--success)')
const offset = computed(() => circumference.value * (1 - (pct.value ?? 0) / 100))
</script>

<template>
  <div class="ring" :style="{ width: size + 'px', height: size + 'px' }">
    <svg :width="size" :height="size" :viewBox="`0 0 ${size} ${size}`">
      <circle :cx="size/2" :cy="size/2" :r="r" fill="none" stroke="var(--track)" stroke-width="10" />
      <circle :cx="size/2" :cy="size/2" :r="r" fill="none" :stroke="color" stroke-width="10"
        stroke-linecap="round" :stroke-dasharray="circumference" :stroke-dashoffset="offset"
        style="transition: stroke-dashoffset .6s ease-out" />
    </svg>
    <div class="center">
      <span class="val num" :style="{ color }">{{ pct == null ? '--' : pct.toFixed(0) + '%' }}</span>
      <span class="lbl">{{ t('ring.label') }}</span>
    </div>
  </div>
</template>
