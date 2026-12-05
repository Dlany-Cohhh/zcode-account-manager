<script setup>
import { Bolt, Minus, Square, X } from 'lucide-vue-next'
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
    <div class="brand"><Bolt :size="15" fill="currentColor" /> zcode-switch</div>
    <div class="drag" data-tauri-drag-region></div>
    <div class="meta">
      <span class="row" style="gap:6px">
        <i class="dot" :class="store.gateway?.running ? 'on' : ''"></i>
        {{ store.gateway?.running ? t('titlebar.gatewayOn', { port: store.gateway.gatewayPort }) : t('titlebar.gatewayOff') }}
      </span>
      <span class="num">{{ store.current?.name || store.overview?.fingerprint?.name || store.overview?.fingerprint?.email || t('titlebar.noAccount') }}</span>
    </div>
    <div class="win-btns">
      <button :title="t('win.minimize')" @click="minimize"><Minus :size="14" /></button>
      <button :title="t('win.maximize')" @click="maximize"><Square :size="12" /></button>
      <button class="close" :title="t('win.close')" @click="close"><X :size="14" /></button>
    </div>
  </header>
</template>
