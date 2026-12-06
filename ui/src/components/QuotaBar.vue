<script setup>
import { computed } from 'vue'
const props = defineProps({ ratio: { type: Number, default: null }, height: { type: Number, default: 7 } })
const pct = computed(() => props.ratio == null ? 0 : Math.max(0, Math.min(100, props.ratio)))
const bg = computed(() => {
  if (props.ratio == null) return 'var(--text-3)'
  if (pct.value < 20) return 'linear-gradient(90deg, var(--danger), #ff8569)'
  if (pct.value < 50) return 'linear-gradient(90deg, var(--accent), var(--accent-2))'
  return 'linear-gradient(90deg, var(--success), #54e2c7)'
})
</script>

<template>
  <div class="bar" :style="{ height: height + 'px' }">
    <i :style="{ width: pct + '%', background: bg }"></i>
  </div>
</template>
