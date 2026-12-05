import { createApp } from 'vue'
import { createPinia } from 'pinia'
import App from './App.vue'
import router from './router'
import { applyLanguage } from './i18n'
import './styles.css'

// 首屏先按系统语言渲染，settings 返回后由 store.loadSettings 覆盖为保存的偏好，
// 避免中文用户先看到一闪而过的英文（或反之）。
applyLanguage('system')

createApp(App).use(createPinia()).use(router).mount('#app')
