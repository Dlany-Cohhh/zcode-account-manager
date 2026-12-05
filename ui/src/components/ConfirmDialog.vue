<script setup>
import { computed, ref, watch } from 'vue'
import { useAppStore } from '../store'
import { t } from '../i18n'
const store = useAppStore()
const open = computed(() => !!store.confirm)
// 需要口令的对话框（导出备份）：确认按钮交出去的是输入的口令而不是 true
const needsPassword = computed(() => !!store.confirm?.password)
const pass = ref('')
// 每次弹出新对话框都从空口令开始
watch(() => store.confirm, () => { pass.value = '' })
const tooShort = computed(() => pass.value.length < 4)
function confirm() {
  store.answer(needsPassword.value ? pass.value : true)
}
</script>

<template>
  <div v-if="open" class="overlay" @click.self="store.answer(false)">
    <div class="dialog" role="dialog" aria-modal="true">
      <h2>{{ store.confirm.title }}</h2>
      <p class="small muted" style="line-height:1.8">{{ store.confirm.body }}</p>
      <div v-if="store.confirm.mode" class="row" style="gap:8px;margin-top:12px">
        <span class="chip" :class="store.confirm.mode === 'hot' ? 'snap' : ''">{{ t('dialog.hotChip') }}</span>
        <span class="chip" :class="store.confirm.mode === 'full' ? 'snap' : ''">{{ t('dialog.fullChip') }}</span>
      </div>
      <form v-if="needsPassword" @submit.prevent="confirm">
        <input class="input" type="password" v-model="pass" :placeholder="t('accounts.passphrase')" autocomplete="new-password" style="margin-top:12px" />
        <div class="tiny muted" style="margin-top:6px">{{ t('dialog.passphraseHint') }}</div>
      </form>
      <div class="btns">
        <button class="btn" @click="store.answer(false)">{{ t('common.cancel') }}</button>
        <button class="btn" :class="store.confirm.danger ? 'danger' : 'primary'" :disabled="needsPassword && tooShort" @click="confirm">
          {{ store.confirm.confirmText || t('common.confirm') }}
        </button>
      </div>
    </div>
  </div>
</template>
