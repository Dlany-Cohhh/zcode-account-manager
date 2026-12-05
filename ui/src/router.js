import { createRouter, createWebHashHistory } from 'vue-router'
import Dashboard from './views/Dashboard.vue'
import Accounts from './views/Accounts.vue'
import Gateway from './views/Gateway.vue'
import Usage from './views/Usage.vue'
import Settings from './views/Settings.vue'
import About from './views/About.vue'

export default createRouter({
  history: createWebHashHistory(),
  routes: [
    { path: '/', redirect: '/dashboard' },
    { path: '/dashboard', name: 'dashboard', component: Dashboard },
    { path: '/accounts', name: 'accounts', component: Accounts },
    { path: '/gateway', name: 'gateway', component: Gateway },
    { path: '/usage', name: 'usage', component: Usage },
    { path: '/settings', name: 'settings', component: Settings },
    { path: '/about', name: 'about', component: About },
  ],
})
