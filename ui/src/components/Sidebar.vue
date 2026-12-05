<script setup>
import { computed } from 'vue'
import { Gauge, Users, Server, ChartColumn, Settings, Info } from 'lucide-vue-next'
import { useAppStore } from '../store'
import { t } from '../i18n'
const store = useAppStore()
// 导航标签要跟着语言走，用 computed 才能在一次切换后全部重算
const items = computed(() => [
  { to: '/dashboard', label: t('nav.dashboard'), icon: Gauge },
  { to: '/accounts', label: t('nav.accounts'), icon: Users },
  { to: '/gateway', label: t('nav.gateway'), icon: Server },
  { to: '/usage', label: t('nav.usage'), icon: ChartColumn },
  { to: '/settings', label: t('nav.settings'), icon: Settings },
  { to: '/about', label: t('nav.about'), icon: Info },
])
const version = computed(() => store.appInfo?.version || '0.1.0')
const themeLabel = computed(() => store.settings?.theme === 'light' ? t('theme.light') : t('theme.dark'))
</script>

<template>
  <nav class="sidebar">
    <RouterLink v-for="item in items" :key="item.to" :to="item.to" class="nav-item" active-class="active">
      <component :is="item.icon" :size="16" /><span>{{ item.label }}</span>
    </RouterLink>
    <div class="foot num">v{{ version }} · {{ themeLabel }}</div>
  </nav>
</template>
