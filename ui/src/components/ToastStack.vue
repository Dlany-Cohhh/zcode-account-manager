<script setup>
import { useAppStore } from '../store'
const store = useAppStore()
</script>

<template>
  <div class="toasts">
    <div v-for="t in store.toasts" :key="t.id" class="toast" :class="{ ok: t.kind==='ok', bad: t.kind==='bad' }">
      <div class="t">{{ t.title }}</div>
      <div v-if="t.body" class="small muted">{{ t.body }}</div>
      <button v-for="a in t.actions" :key="a.label" class="btn sm" style="margin-top:8px" @click="a.action(); store.dismiss(t.id)">{{ a.label }}</button>
    </div>
  </div>
</template>
