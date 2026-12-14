import { defineConfig } from 'vitest/config'
import vue from '@vitejs/plugin-vue'
import path from 'path'
import { NODE_ENV_TESTS, SHARED_DOM_TESTS } from './src/test-suites'

/**
 * 前端测试分三个 project 跑（分层依据、名单含义与维护约定见 `src/test-suites.ts`）。
 *
 * 优化背景（实测，32 核 / 33GB，238 个测试文件 / 2323 例，原始配置墙钟 334s）：
 * 单文件固定开销 ~3.9s（jsdom environment 1.85s + setup 1.5s + transform 1.1s），
 * 而用例本身多为毫秒级。55 个文件的子集里 environment 累计 328s ≈ worker 时间的 57%
 * —— 瓶颈是「每个文件重新建环境 + 重新装模块图」，不是断言。
 *
 * 三组按代价从低到高：
 *   ① logic  : 不建 jsdom、复用模块图 —— 纯逻辑用例
 *   ② shared : 建 jsdom、复用模块图 —— 需要 DOM 但不做模块替换的用例
 *   ③ isolated: 建 jsdom、每文件重建模块图 —— 用了 vi.mock / vi.resetModules 的用例
 *
 * ③ 不能并入 ② 是机制性的：`vi.mock` 会泄漏给同 worker 后续文件，`vi.resetModules()`
 * 在共享模块图下拿不到新实例，`enableAutoUnmount` 重复注册直接抛错。
 * 详见 src/test-suites.ts 的注释。
 *
 * 并发不是可调项：实测 24/32 worker 反而比 16 worker 慢（329s / 335s vs 306s），
 * 已到内存带宽与磁盘 IO 的饱和点，故沿用 50%。
 */
export default defineConfig({
  plugins: [vue()],
  resolve: {
    alias: {
      '@': path.resolve(import.meta.dirname, 'src'),
    },
  },
  test: {
    projects: [
      // ① 纯逻辑：node 环境 + 复用模块图（省掉整份 jsdom 创建）。
      {
        extends: true,
        test: {
          name: 'logic',
          environment: 'node',
          globals: true,
          setupFiles: ['src/test-setup.ts'],
          include: NODE_ENV_TESTS,
          isolate: false,
          pool: 'forks',
          testTimeout: 15_000,
          hookTimeout: 20_000,
          maxWorkers: '50%',
        },
      },

      // ② 需要 DOM、但不做模块替换：jsdom + 复用模块图（比隔离快 ~2.9x）。
      {
        extends: true,
        test: {
          name: 'shared',
          environment: 'jsdom',
          globals: true,
          setupFiles: ['src/test-setup.ts'],
          include: SHARED_DOM_TESTS,
          isolate: false,
          pool: 'forks',
          testTimeout: 15_000,
          hookTimeout: 20_000,
          maxWorkers: '50%',
        },
      },

      // ③ 其余全部（含所有 vi.mock 用例）：jsdom + 每文件隔离，正确性基线。
      {
        extends: true,
        test: {
          name: 'isolated',
          environment: 'jsdom',
          globals: true,
          setupFiles: ['src/test-setup.ts'],
          include: ['src/**/*.{test,spec}.ts'],
          exclude: ['node_modules/**', 'dist/**', ...NODE_ENV_TESTS, ...SHARED_DOM_TESTS],
          // 必须是 true：这组收容所有 `vi.mock` / `vi.resetModules` / `enableAutoUnmount`
          // 用例，三者都与共享模块图机制冲突（写 false 会让它们在同 worker 内互相污染，
          // 典型症状是 `enableAutoUnmount cannot be called more than once` 与串味 mock）。
          isolate: true,
          pool: 'forks',
          testTimeout: 15_000,
          hookTimeout: 20_000,
          maxWorkers: '50%',
        },
      },
    ],
  },
})
