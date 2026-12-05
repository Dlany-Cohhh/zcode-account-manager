<script setup>
import { onMounted } from 'vue'
import { useAppStore } from './store'
import TitleBar from './components/TitleBar.vue'
import Sidebar from './components/Sidebar.vue'
import ConfirmDialog from './components/ConfirmDialog.vue'
import CaptchaModal from './components/CaptchaModal.vue'
import ToastStack from './components/ToastStack.vue'
const store = useAppStore()
onMounted(() => { store.subscribeEvents(); store.loadAll() })
</script>

<template>
  <div class="window">
    <TitleBar />
    <div class="body">
      <Sidebar />
      <main class="content">
        <RouterView v-slot="{ Component }">
          <Transition name="page-enter"><component :is="Component" /></Transition>
        </RouterView>
      </main>
    </div>
    <ConfirmDialog />
    <CaptchaModal v-if="store.captcha" />
    <ToastStack />
  </div>
</template>
