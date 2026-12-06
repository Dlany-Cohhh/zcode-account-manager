<script setup>
import { computed } from 'vue'
import { FolderOpen, Stethoscope } from 'lucide-vue-next'
import BrandIcon from '../components/BrandIcon.vue'
import { useAppStore } from '../store'
import { call } from '../api'
import { t } from '../i18n'
const store = useAppStore()
const version = computed(() => store.appInfo?.version || '0.1.0')
const openDataDir = () => call('open_data_dir').catch((e) => store.toast('bad', t('toast.openFailed'), String(e?.message || e)))
</script>

<template>
  <div>
    <div class="card" style="text-align:center;padding:36px">
      <div style="display:inline-flex;justify-content:center;margin-bottom:4px">
        <BrandIcon :size="54" />
      </div>
      <div style="font-size:20px;font-weight:600;letter-spacing:.02em;margin:8px 0 2px">ZDeck</div>
      <div class="num small muted">v{{ version }} · Tauri 2 + Vue 3 + Rust</div>
      <div class="row" style="justify-content:center;gap:8px;margin:18px 0">
        <button class="btn" disabled :title="t('about.updateHint')">{{ t('about.checkUpdate') }}</button>
        <button class="btn" @click="openDataDir"><FolderOpen :size="13" />{{ t('set.openDataDir') }}</button>
        <button class="btn" :disabled="store.busy.diag_export" :title="t('about.exportDiagHint')" @click="store.exportDiagnostics"><Stethoscope :size="13" />{{ t('about.exportDiag') }}</button>
      </div>
      <div class="small muted" style="max-width:560px;margin:0 auto;line-height:1.9">
        {{ t('about.dataDir') }}<span class="num">{{ store.appInfo?.dataDir || t('common.dash') }}</span><br>
        {{ t('about.license') }}<br>
        {{ t('about.disclaimer') }}
      </div>
    </div>
  </div>
</template>
