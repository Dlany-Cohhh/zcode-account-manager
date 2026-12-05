<script setup>
import { computed } from 'vue'
const props = defineProps({ ratio: { type: Number, default: null }, height: { type: Number, default: 6 } })
const pct = computed(() => props.ratio == null ? 0 : Math.max(0, Math.min(100, props.ratio)))
const color = computed(() => props.ratio == null ? 'var(--text-2)' : pct.value < 20 ? 'var(--danger)' : pct.value < 50 ? 'var(--accent)' : 'var(--success)')
</script>

<template>
  <div class="bar" :style="{ height: height + 'px' }">
    <i :style="{ width: pct + '%', background: color }"></i>
  </div>
</template>
