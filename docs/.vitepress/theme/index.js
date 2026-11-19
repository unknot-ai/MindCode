import { h } from 'vue'
import DefaultTheme from 'vitepress/theme'
import CopyPage from './CopyPage.vue'
import HomePage from './HomePage.vue'
import './style.css'

export default {
  extends: DefaultTheme,
  Layout: () => h(DefaultTheme.Layout, null, {
    'aside-outline-after': () => h(CopyPage),
    'home-hero-before': () => h(HomePage)
  })
}
