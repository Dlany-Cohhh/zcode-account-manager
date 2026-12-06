<script setup>
defineProps({ size: { type: Number, default: 24 } })
</script>

<template>
  <svg :width="size" :height="size" viewBox="0 0 64 64" fill="none" xmlns="http://www.w3.org/2000/svg" style="display:block;flex:none">
    <defs>
      <linearGradient id="zdeck-bg" x1="8" y1="4" x2="56" y2="60" gradientUnits="userSpaceOnUse">
        <stop offset="0%" stop-color="#1E2330" />
        <stop offset="100%" stop-color="#0D1016" />
      </linearGradient>
      <linearGradient id="zdeck-z" x1="16" y1="16" x2="48" y2="48" gradientUnits="userSpaceOnUse">
        <stop offset="0%" stop-color="#FFD67E" />
        <stop offset="100%" stop-color="#E49A24" />
      </linearGradient>
    </defs>
    <rect x="3" y="3" width="58" height="58" rx="14" fill="url(#zdeck-bg)" stroke="rgba(255,255,255,0.12)" stroke-width="1.2" />
    <rect x="15" y="16" width="34" height="7.4" rx="2.4" fill="url(#zdeck-z)" />
    <rect x="15" y="40.6" width="34" height="7.4" rx="2.4" fill="url(#zdeck-z)" />
    <path d="M39.2 21.8H48.2L24.8 42.2H15.8L39.2 21.8Z" fill="url(#zdeck-z)" />
    <circle cx="44.5" cy="32" r="3.4" fill="#2FD1B2" />
  </svg>
</template>
