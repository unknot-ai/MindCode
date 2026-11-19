<script setup>
import { computed, onUnmounted, ref } from 'vue'
import terminalImage from './assets/mindcode-tui.png'

const command = 'curl -fsSL https://ai.taihua.site/cli/install.sh | bash'
const state = ref('idle')
const copyLabel = computed(() => ({ idle: '复制安装命令', copied: '已复制', error: '复制失败，重试' })[state.value])
let timer
onUnmounted(() => clearTimeout(timer))

async function copyCommand() {
  clearTimeout(timer)
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(command)
    } else {
      const focused = document.activeElement
      const input = document.createElement('textarea')
      input.value = command
      input.readOnly = true
      input.style.cssText = 'position:fixed;left:-9999px;top:0;opacity:0'
      document.body.appendChild(input)
      try {
        input.focus({ preventScroll: true })
        input.select()
        input.setSelectionRange(0, command.length)
        if (!document.execCommand('copy')) throw new Error('Copy failed')
      } finally {
        input.remove()
        focused?.focus({ preventScroll: true })
      }
    }
    state.value = 'copied'
    timer = setTimeout(() => { state.value = 'idle' }, 2000)
  } catch {
    state.value = 'error'
  }
}
</script>

<template>
  <main class="mindcode-home">
    <section class="home-intro" aria-labelledby="home-title">
      <h1 id="home-title">
        <img class="home-wordmark" src="/mindcode-wordmark-dark.svg" alt="MindCode" width="576" height="192" />
      </h1>
      <p class="home-description">终端里的 AI 编程助手。</p>
      <div class="home-install">
        <span class="install-prompt" aria-hidden="true">$</span>
        <code>{{ command }}</code>
        <button class="install-copy" type="button" :aria-label="copyLabel" :title="copyLabel" @click="copyCommand">
          <svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round">
            <path v-if="state === 'copied'" d="m5 12 4 4L19 6" />
            <template v-else>
              <rect x="8" y="8" width="12" height="12" rx="2" />
              <path d="M16 8V4a2 2 0 0 0-2-2H4a2 2 0 0 0-2 2v10a2 2 0 0 0 2 2h4" />
            </template>
          </svg>
        </button>
      </div>
      <span class="install-status" :class="{ 'is-error': state === 'error' }" role="status">{{ state === 'idle' ? '' : copyLabel }}</span>
      <a class="home-docs-link" href="/docs/">阅读文档 <span aria-hidden="true">→</span></a>
    </section>
    <img class="home-terminal" :src="terminalImage" alt="MindCode 终端界面，显示标志、会话入口和任务输入框" width="853" height="499" fetchpriority="high" />
  </main>
</template>

<style scoped>
.mindcode-home { max-width: 917px; margin: 0 auto; padding: 48px 32px 0; }
.home-intro { display: flex; flex-direction: column; align-items: center; text-align: center; }
.home-intro h1 { margin: 0; width: min(432px, 100%); }
.home-wordmark { display: block; width: 100%; height: auto; }
.home-description { margin: 12px 0 32px; color: var(--vp-c-text-2); font-size: 19px; line-height: 1.7; }
.home-install { display: flex; align-items: center; gap: 14px; width: fit-content; max-width: 100%; padding: 10px 10px 10px 20px; border: 1px solid var(--vp-c-divider); border-radius: 10px; background: var(--vp-c-bg-soft); text-align: left; }
.install-prompt { color: var(--vp-c-text-3); font-family: var(--vp-font-family-mono); }
.home-install code { min-width: 0; overflow-wrap: anywhere; font-family: var(--vp-font-family-mono); font-size: 14px; line-height: 1.8; }
.install-copy { display: flex; align-items: center; justify-content: center; width: 36px; height: 36px; flex: none; border-radius: 6px; color: var(--vp-c-text-2); cursor: pointer; }
.install-copy:hover { color: var(--vp-c-text-1); background: #eaeaea; }
.install-copy svg { width: 18px; height: 18px; }
.install-copy:focus-visible, .home-docs-link:focus-visible { outline: 2px solid var(--vp-c-text-1); outline-offset: 4px; }
.install-status { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); }
.install-status.is-error { position: static; width: auto; height: auto; clip-path: none; margin-top: 8px; font-size: 13px; }
.home-docs-link { display: inline-flex; align-items: center; gap: 10px; padding: 8px 4px; margin-top: 18px; font-size: 15px; font-weight: 500; }
.home-docs-link:hover { color: var(--vp-c-text-2); }
.home-terminal { display: block; width: 100%; height: auto; margin: 52px auto 0; border-radius: 12px; box-shadow: 0 8px 32px rgb(0 0 0 / 8%); }
@media (max-width: 639px) {
  .mindcode-home { padding: 32px 20px 0; }
  .home-intro h1 { width: 320px; max-width: 100%; }
  .home-description { margin: 12px 0 24px; font-size: 17px; }
  .home-install { gap: 10px; padding-left: 14px; }
  .home-install code { font-size: 12px; }
  .home-terminal { margin-top: 36px; border-radius: 7px; }
}
</style>
