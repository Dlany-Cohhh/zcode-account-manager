<script setup>
import { Minus, Square, X } from 'lucide-vue-next'
import BrandIcon from './BrandIcon.vue'
import { useAppStore } from '../store'
import { call } from '../api'
import { t } from '../i18n'
const store = useAppStore()
const minimize = () => call('window_minimize')
const maximize = () => call('window_toggle_maximize')
const close = () => call('window_close')
</script>

<template>
  <header class="titlebar" data-tauri-drag-region>
    <div class="brand">
      <BrandIcon :size="24" />
      <span>ZDeck</span>
    </div>
    <div class="drag" data-tauri-drag-region></div>
    <div class="meta">
      <i class="dot" :class="store.current ? 'on' : ''"></i>
      <span class="num">{{ store.current?.name || store.overview?.fingerprint?.name || store.overview?.fingerprint?.email || t('titlebar.noAccount') }}</span>
    </div>
    <div class="win-btns">
      <button :title="t('win.minimize')" @click="minimize"><Minus :size="14" /></button>
      <button :title="t('win.maximize')" @click="maximize"><Square :size="12" /></button>
      <button class="close" :title="t('win.close')" @click="close"><X :size="14" /></button>
    </div>
  </header>
</template>
