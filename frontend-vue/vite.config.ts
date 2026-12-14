import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'
import { fileViewerRenderers } from '@file-viewer/vite-plugin'
import Components from 'unplugin-vue-components/vite'
import { AntDesignVueResolver } from 'unplugin-vue-components/resolvers'
import { compression, defineAlgorithm } from 'vite-plugin-compression2'
import AutoImport from 'unplugin-auto-import/vite'
import { visualizer } from 'rollup-plugin-visualizer'
import path from 'path'
import { fileURLToPath } from 'url'
import { constants as zlibConstants } from 'zlib'

const __dirname = import.meta.dirname ?? path.dirname(fileURLToPath(import.meta.url))

// 预压缩只对**文本**资产有意义：JS/CSS/HTML/SVG/JSON/源码映射。
//
// 刻意**不含** wasm / 图片 / 字体：
//   * `.wasm` 自身带压缩段，再压一遍收益 <3%，却要过一遍 CPU；
//   * `.woff2` / `.otf` / `.ttf` 已是压缩容器，实测 `.br` 几乎不缩体积
//     （本仓 `ppt-font-cjk.otf` 12.5MB 压完仍 12.5MB），只会往 dist 里多堆 64MB 死重量；
//   * nginx 基础镜像没有 ngx_brotli，`.br` 在这些路径上根本没有消费方。
const COMPRESSIBLE_ASSETS = /\.(?:js|mjs|cjs|css|html|svg|json|map|txt|xml)$/

// 开发代理指向的后端：默认与 run.py 的 Gateway 端口一致，可用环境变量覆盖。
const API_ORIGIN = process.env.CHIRON_DEV_API_ORIGIN || 'http://localhost:8080'
const WS_ORIGIN = API_ORIGIN.replace(/^http/, 'ws')

// https://vite.dev/config/
export default defineConfig(({ mode }) => ({
  // 桌面壳（--mode desktop）用 loadFile 从 file:// 打开 dist：资源必须是相对路径，
  // 否则 /assets/* 会解析成 file:///X:/assets/*。Web 构建保持根绝对路径。
  base: mode === 'desktop' ? './' : '/',
  plugins: [
    vue(),
    fileViewerRenderers({
      copyAssets: true,
      // 默认 inject=true 会把 `virtual:file-viewer-renderers` 作为 **entry 的静态模块**
      // 注入 index.html —— 于是 pdfjs/docx/diagram 这些大块全部进首屏 modulepreload
      // （实测 vendor-fileviewer 1.8MB br、vendor-diagram 636KB br）。
      // MediaView 本身就是懒加载路由，并且显式传 `preset: allPreset`，不需要入口注册。
      inject: false,
    }),
    AutoImport({
      imports: ['vue', 'vue-router'],
      dts: 'src/auto-imports.d.ts',
    }),
    // antd 按需引入：只打包模板中实际使用的 a-* 组件，显著削减首屏体积。
    // 组件样式由 antd v4 cssinjs 运行时注入，无需额外 style 导入。
    Components({
      resolvers: [AntDesignVueResolver({ importStyle: false })],
      dts: 'src/components.d.ts',
    }),
    // Gzip 压缩：减少传输体积。
    //
    // **只压可压缩的文本资产**。此前靠 `exclude` 逐个拉黑，漏掉 `.wasm` / 字体 / 图片 ——
    // 于是 62MB 的 assets（含 4MB 的 iwork/RTFJS 块与数十 MB wasm vendor）全部进压缩队列，
    // 而二进制本来就压不动，纯烧 CPU。
    compression({
      algorithms: [defineAlgorithm('gzip', { level: 6 })],
      include: COMPRESSIBLE_ASSETS,
      threshold: 1024,
      deleteOriginalAssets: false,
    }),
    // Brotli 压缩：更高压缩比。
    //
    // 质量从默认 11 降到 9：插件的 scheduler 默认只给 1 个并发名额给「高质量」压缩
    // （quality >= 10 判为 high memory），q11 就变成**单线程串行**压完全部 assets ——
    // 实测占满 10 分钟构建里的 88s（runner 66.6s + closeBundle 21.9s），是构建第一大耗时。
    // q9 在 JS/CSS 上体积只差 1~2%，但不再受单并发门控，可并行吃满 CPU。
    compression({
      algorithms: [defineAlgorithm('brotliCompress', {
        params: { [zlibConstants.BROTLI_PARAM_QUALITY]: 9 },
      })],
      include: COMPRESSIBLE_ASSETS,
      threshold: 1024,
      deleteOriginalAssets: false,
    }),
    ...(process.env.ANALYZE ? [visualizer({
      open: true,
      gzipSize: true,
      brotliSize: true,
      filename: 'dist/stats.html',
    }) as any] : []),
  ],
  resolve: {
    alias: {
      '@': path.resolve(__dirname, 'src'),
    },
    // 强制 Vue 单实例：pnpm 为 ant-design-vue/@ant-design/icons-vue 解析到
    // node_modules/.pnpm 下的 vue@3.5.41，与 app 的 vue@3.5.39 不一致，
    // 导致 provide/inject 上下文断裂（prefixCls undefined）
    dedupe: ['vue'],
  },
  server: {
    // 代理后端 API：避免开发时 CORS 跨域问题（后端 CORS_ORIGINS 仅含 5173）
    proxy: {
      '/v1': {
        target: API_ORIGIN,
        changeOrigin: true,
      },
      '/events': {
        target: API_ORIGIN,
        changeOrigin: true,
      },
      '/ws': {
        target: WS_ORIGIN,
        ws: true,
      },
      '/metrics': {
        target: API_ORIGIN,
        changeOrigin: true,
      },
      // S 修复：/submit /cancel /media 为网关非 /v1 前缀路由，dev 亦需代理
      '/submit': {
        target: API_ORIGIN,
        changeOrigin: true,
      },
      '/cancel': {
        target: API_ORIGIN,
        changeOrigin: true,
      },
      '/media': {
        target: API_ORIGIN,
        changeOrigin: true,
      },
    },
  },
  build: {
    target: 'es2020',
    minify: 'esbuild',
    sourcemap: false,
    cssCodeSplit: true,
    chunkSizeWarningLimit: 1000,
    // 启用 Treeshaking
    rollupOptions: {
      output: {
        // 优化代码分割和 tree-shaking
        hoistTransitiveImports: false,
      },
      // 强制 tree-shaking
      treeshake: {
        moduleSideEffects: 'no-external',
      },
    },
  },
}))
