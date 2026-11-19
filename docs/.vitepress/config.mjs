import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { defineConfig } from 'vitepress'

const docsDir = fileURLToPath(new URL('../', import.meta.url))
const sidebar = []
let section
for (const line of readFileSync(resolve(docsDir, 'SUMMARY.md'), 'utf8').split('\n')) {
  if (line.startsWith('## ')) {
    const text = line.slice(3).trim()
    section = { text, items: [], ...(text === '原理' ? { collapsed: false } : {}) }
    sidebar.push(section)
  }
  const entry = line.match(/^- \[([^\]]+)\]\(([^)]+)\.md\)/)
  if (entry) {
    const route = entry[2].replace(/README$/, 'index')
    const item = { text: entry[1], link: route === 'index' ? '/docs/' : `/docs/${route}` }
    if (section) section.items.push(item)
    else sidebar.push(item)
  }
}

export default defineConfig({
  lang: 'zh-CN',
  title: 'MindCode',
  titleTemplate: ':title · MindCode',
  description: 'MindCode，运行在终端中的 AI 编程助手。',
  appearance: false,
  srcExclude: [
    'private/**', 'contributing/**', 'SUMMARY.md', 'node_modules/**',
    // Architecture sources remain in the repository, outside the public site.
    'concepts/overview.md',
    'concepts/crates.md',
    'concepts/execution.md',
    'concepts/permissions-and-agents.md',
    'concepts/storage-and-recovery.md'
  ],
  rewrites(id) {
    if (id === 'index.md') return id
    return `docs/${id.replace(/(^|\/)README\.md$/, '$1index.md')}`
  },
  head: [['link', { rel: 'icon', type: 'image/svg+xml', href: '/mindcode-icon.svg' }]],
  vite: {
    publicDir: resolve(docsDir, '../assets/brand'),
    resolve: {
      alias: [{
        find: /^.*\/VPLocalNavOutlineDropdown\.vue$/,
        replacement: fileURLToPath(new URL('./theme/PageOutlineMenu.vue', import.meta.url))
      }]
    }
  },
  transformPageData(page, { siteConfig }) {
    if (page.filePath) {
      return { rawMarkdown: readFileSync(resolve(siteConfig.srcDir, page.filePath), 'utf8') }
    }
  },
  themeConfig: {
    logo: { src: '/mindcode-mark-dark.svg', alt: '' },
    siteTitle: 'MindCode',
    nav: [
      { text: 'Home', link: '/', activeMatch: '^/$' },
      { text: '文档', link: '/docs/', activeMatch: '^/docs/(?!reference/)' },
      { text: '参考手册', link: '/docs/reference/cli', activeMatch: '^/docs/reference/' },
      { text: '快速开始', link: '/docs/getting-started/quickstart' }
    ],
    sidebar: { '/docs/': sidebar },
    outline: { level: [2, 3], label: '页面大纲' },
    docFooter: { prev: '上一篇', next: '下一篇' },
    sidebarMenuLabel: '目录',
    returnToTopLabel: '回到顶部',
    skipToContentLabel: '跳转到正文',
    search: {
      provider: 'local',
      options: {
        miniSearch: {
          options: {
            tokenize: (text) => Array.from(new Intl.Segmenter('zh-CN', { granularity: 'word' }).segment(text), item => item.segment).filter(word => /[\p{L}\p{N}]/u.test(word))
          }
        },
        translations: {
          button: { buttonText: '搜索文档', buttonAriaLabel: '搜索文档' },
          modal: {
            displayDetails: '显示详细列表', resetButtonTitle: '清空搜索', backButtonTitle: '关闭搜索', noResultsText: '没有找到相关内容',
            footer: { selectText: '选择', selectKeyAriaLabel: '回车', navigateText: '切换', navigateUpKeyAriaLabel: '上箭头', navigateDownKeyAriaLabel: '下箭头', closeText: '关闭', closeKeyAriaLabel: 'Esc' }
          }
        }
      }
    }
  }
})
