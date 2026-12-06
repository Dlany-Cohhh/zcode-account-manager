<script setup>
import { ref, computed, watch, onBeforeUnmount } from 'vue'
import { t } from '../i18n'

const props = defineProps({
  ratio: { type: Number, default: null },
  size: { type: Number, default: 198 },
})

const cx = computed(() => props.size / 2)
const cy = computed(() => props.size / 2)
const r = computed(() => props.size / 2 - 22)
const circumference = computed(() => 2 * Math.PI * r.value)
const targetPct = computed(() => props.ratio == null ? null : Math.max(0, Math.min(100, props.ratio)))

// 平滑数值与弧线同步驱动（含首次入场扫表与切换账号过渡）
const displayPct = ref(0)
let rafId = 0

function animateTo(target) {
  cancelAnimationFrame(rafId)
  if (target == null) {
    displayPct.value = 0
    return
  }
  const reduced = typeof matchMedia !== 'undefined' && matchMedia('(prefers-reduced-motion: reduce)').matches
  if (reduced) {
    displayPct.value = target
    return
  }
  const from = displayPct.value
  const delta = target - from
  if (Math.abs(delta) < 0.05) {
    displayPct.value = target
    return
  }
  const duration = 760
  const start = performance.now()
  const step = (now) => {
    const tNorm = Math.min(1, (now - start) / duration)
    // easeOutCubic：起手利落、收尾稳准
    const eased = 1 - Math.pow(1 - tNorm, 3)
    displayPct.value = from + delta * eased
    if (tNorm < 1) {
      rafId = requestAnimationFrame(step)
    } else {
      displayPct.value = target
    }
  }
  rafId = requestAnimationFrame(step)
}

watch(targetPct, (next) => animateTo(next), { immediate: true })
onBeforeUnmount(() => cancelAnimationFrame(rafId))

const isDanger = computed(() => targetPct.value != null && targetPct.value < 20)
const valueColor = computed(() => {
  if (targetPct.value == null) return 'var(--text-2)'
  if (isDanger.value) return 'var(--danger)'
  return 'var(--text-1)'
})
const offset = computed(() => circumference.value * (1 - displayPct.value / 100))

// 弧线前端的光点坐标
const tip = computed(() => {
  const angle = ((displayPct.value / 100) * 360 - 90) * (Math.PI / 180)
  return {
    x: cx.value + r.value * Math.cos(angle),
    y: cy.value + r.value * Math.sin(angle),
  }
})

// 60 道精密表盘刻度：随当前进度点亮已扫过的刻度
const ticks = computed(() => {
  const list = []
  const outer = props.size / 2 - 4
  const litCount = targetPct.value == null ? 0 : Math.round((displayPct.value / 100) * 60)
  for (let i = 0; i < 60; i += 1) {
    const major = i % 5 === 0
    const inner = outer - (major ? 8 : 4.5)
    const angle = (i * 6 - 90) * (Math.PI / 180)
    const lit = i < litCount
    list.push({
      i,
      major,
      lit,
      x1: cx.value + inner * Math.cos(angle),
      y1: cy.value + inner * Math.sin(angle),
      x2: cx.value + outer * Math.cos(angle),
      y2: cy.value + outer * Math.sin(angle),
    })
  }
  return list
})
</script>

<template>
  <div class="ring" :style="{ width: size + 'px', height: size + 'px' }">
    <svg :width="size" :height="size" :viewBox="`0 0 ${size} ${size}`">
      <defs>
        <linearGradient id="dial-accent" x1="0%" y1="0%" x2="100%" y2="100%">
          <stop offset="0%" stop-color="var(--accent-2)" />
          <stop offset="100%" stop-color="var(--accent)" />
        </linearGradient>
        <linearGradient id="dial-danger" x1="0%" y1="0%" x2="100%" y2="100%">
          <stop offset="0%" stop-color="#ff8569" />
          <stop offset="100%" stop-color="var(--danger)" />
        </linearGradient>
        <linearGradient id="dial-sweep" x1="0%" y1="0%" x2="100%" y2="0%">
          <stop offset="0%" stop-color="var(--accent)" stop-opacity="0" />
          <stop offset="100%" stop-color="var(--accent-2)" stop-opacity="0.45" />
        </linearGradient>
        <filter id="dial-glow" x="-25%" y="-25%" width="150%" height="150%">
          <feGaussianBlur stdDeviation="3.5" result="blur" />
          <feMerge>
            <feMergeNode in="blur" />
            <feMergeNode in="SourceGraphic" />
          </feMerge>
        </filter>
      </defs>

      <!-- 外圈 60 道精密刻度（已扫过区间点亮） -->
      <g>
        <line
          v-for="tick in ticks"
          :key="tick.i"
          :x1="tick.x1"
          :y1="tick.y1"
          :x2="tick.x2"
          :y2="tick.y2"
          :stroke="tick.lit ? (isDanger ? 'var(--danger)' : 'var(--accent)') : (tick.major ? 'var(--text-3)' : 'var(--border)')"
          :stroke-width="tick.major ? 1.5 : 1"
          :opacity="tick.lit ? (tick.major ? 0.95 : 0.65) : (tick.major ? 0.6 : 0.45)"
          stroke-linecap="round"
        />
      </g>

      <!-- 底轨 -->
      <circle
        :cx="cx"
        :cy="cy"
        :r="r"
        fill="none"
        stroke="var(--track)"
        stroke-width="9"
        :transform="`rotate(-90 ${cx} ${cy})`"
      />

      <!-- 细微环境扫描流光弧 -->
      <g v-if="targetPct != null" class="dial-orbit" :style="{ transformOrigin: `${cx}px ${cy}px` }">
        <circle
          :cx="cx"
          :cy="cy"
          :r="r - 11"
          fill="none"
          stroke="url(#dial-sweep)"
          stroke-width="1.5"
          stroke-linecap="round"
          :stroke-dasharray="`${(r - 11) * 1.1} ${(r - 11) * 6}`"
        />
      </g>

      <!-- 渐变进度弧（轻微呼吸柔光） -->
      <circle
        v-if="targetPct != null"
        class="dial-arc"
        :cx="cx"
        :cy="cy"
        :r="r"
        fill="none"
        :stroke="isDanger ? 'url(#dial-danger)' : 'url(#dial-accent)'"
        stroke-width="9"
        stroke-linecap="round"
        :stroke-dasharray="circumference"
        :stroke-dashoffset="offset"
        :transform="`rotate(-90 ${cx} ${cy})`"
        filter="url(#dial-glow)"
      />

      <!-- 进度前沿呼吸光点 -->
      <g v-if="targetPct != null && displayPct > 1">
        <circle
          class="dial-tip-halo"
          :cx="tip.x"
          :cy="tip.y"
          r="7.5"
          :fill="isDanger ? 'var(--danger)' : 'var(--accent-2)'"
        />
        <circle
          :cx="tip.x"
          :cy="tip.y"
          r="3.2"
          fill="#ffffff"
        />
      </g>
    </svg>
    <div class="center">
      <span class="val num" :style="{ color: valueColor }">{{ targetPct == null ? '--' : displayPct.toFixed(1).replace(/\.0$/, '') + '%' }}</span>
      <span class="lbl">{{ t('ring.label') }}</span>
    </div>
  </div>
</template>
