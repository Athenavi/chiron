/**
 * vitest 分层清单（**唯一事实来源**，由 `vitest.config.ts` 的 projects 消费）。
 *
 * 为什么要分层：前端全量用例的墙钟耗时里**每文件的固定开销**占大头 —— 每个 jsdom 环境
 * 要新建 ~1.9s、setup 再 ~1.5s，而用例本身多为毫秒级。实测 56 个文件的环境创建累计 328s，
 * 约占 worker 总时间的 57%。断言逻辑不是瓶颈，**建环境 + 装模块图**才是。
 *
 * 三份名单对应三种代价，越靠上越快：
 *
 *  1) {@link NODE_ENV_TESTS} —— `environment: 'node'` + `isolate: false`。
 *     纯逻辑用例（工具函数、投影/收敛逻辑、composable 的纯计算分支），不碰 DOM，
 *     连 jsdom 都不用建。加了文件后 environment 累计耗时直接归零。
 *
 *  2) {@link SHARED_DOM_TESTS} —— `environment: 'jsdom'` + `isolate: false`。
 *     需要 DOM 但**不依赖模块替换**的用例：同 worker 内复用模块图（比隔离快 ~2.9x）。
 *
 *  3) 其余文件（全量减去以上两份）—— `environment: 'jsdom'` + `isolate: true`。
 *     **无名单**，由通配符加否定项自动算出：新增测试默认落在这里，即最保守的那组。
 *
 * 之所以 3) 不能也关掉 isolate（这三条都与共享模块图**机制上冲突**，改测试也修不掉）：
 *
 *  - **`vi.mock` / `vi.hoisted`**：mock 注册挂在模块图缓存上，会泄漏给同 worker 后续文件。
 *    典型症状是「单跑绿、全量红」，报 `No "X" export is defined on the "Y" mock`。
 *  - **`vi.resetModules()`**：它清的是*当前模块图*的缓存；共享状态下再 `import()`
 *    拿到的仍是同一个旧实例（`loadApi()` 这类「每例重新加载模块」的写法因此失效）。
 *  - **`enableAutoUnmount(afterEach)`**：VTU 用模块级布尔量防重复注册，
 *    同一 worker 里第二个文件调用会直接抛 `cannot be called more than once`。
 *
 * 维护约定：
 *  - 新写**纯逻辑**测试（不碰 DOM）→ 加进 {@link NODE_ENV_TESTS}；
 *  - 新写**组件测试**且**不打算用 `vi.mock`** → 加进 {@link SHARED_DOM_TESTS}，享受复用；
 *  - 用了 `vi.mock` 的组件测试**不要登记**，自动落到隔离组即可；
 *  - 某个共享组文件出现「单跑绿、全量红」，说明它其实依赖了模块级单例状态
 *    （localStorage / documentElement / 模块内缓存），把它从名单里删掉退回隔离组，
 *    **不要**为了提高覆盖率把整个项目改回全部隔离。
 */

/** 不碰 DOM 的纯逻辑用例：node 环境 + 复用模块图（87 个）。 */
export const NODE_ENV_TESTS: readonly string[] = [
  'src/api/__tests__/deps.spec.ts',
  'src/api/__tests__/knowledgeStatus.spec.ts',
  'src/api/__tests__/listModels.spec.ts',
  'src/api/__tests__/memoryOrganize.spec.ts',
  'src/components/__tests__/accountMenu.spec.ts',
  'src/components/chat/__tests__/chat-types.spec.ts',
  'src/components/chat/__tests__/chatHistory.test.ts',
  'src/components/chat/__tests__/chatLayout.spec.ts',
  'src/components/chat/__tests__/contextChips.spec.ts',
  'src/components/chat/__tests__/diffParse.spec.ts',
  'src/components/chat/__tests__/effort.spec.ts',
  'src/components/chat/__tests__/ime.spec.ts',
  'src/components/chat/__tests__/ink.spec.ts',
  'src/components/chat/__tests__/interactionScope.spec.ts',
  'src/components/chat/__tests__/pathLink.spec.ts',
  'src/components/chat/__tests__/pendingReconcile.spec.ts',
  'src/components/chat/__tests__/pluginCommands.spec.ts',
  'src/components/chat/__tests__/sessionRuntimeReactivity.test.ts',
  'src/components/chat/__tests__/sessionTags.spec.ts',
  'src/components/chat/__tests__/sseProjection.spec.ts',
  'src/components/chat/__tests__/subagentOutput.spec.ts',
  'src/components/chat/__tests__/todoProjection.spec.ts',
  'src/components/chat/__tests__/traceWindow.spec.ts',
  'src/components/chat/__tests__/transcriptAnchor.spec.ts',
  'src/components/chat/__tests__/transcriptMeasurementLedger.spec.ts',
  'src/components/chat/__tests__/transcriptProjection.spec.ts',
  'src/components/chat/__tests__/transcriptSearch.spec.ts',
  'src/components/chat/__tests__/transcriptViewport.spec.ts',
  'src/components/chat/__tests__/transcriptWindow.spec.ts',
  'src/components/plugins/__tests__/pluginBridge.spec.ts',
  'src/components/workbench/__tests__/agentTouched.spec.ts',
  'src/components/workbench/__tests__/paths.spec.ts',
  'src/components/workbench/__tests__/previewCode.spec.ts',
  'src/composables/__tests__/layoutBreakpoints.spec.ts',
  'src/composables/__tests__/rovingFocus.spec.ts',
  'src/composables/__tests__/useChatRunState.eviction.spec.ts',
  'src/composables/__tests__/useChatRunState.spec.ts',
  'src/composables/__tests__/useChatSse.spec.ts',
  'src/composables/__tests__/useChatStreamText.spec.ts',
  'src/composables/__tests__/useCrudResource.spec.ts',
  'src/composables/__tests__/usePlanApproval.spec.ts',
  'src/composables/__tests__/useSessionActivity.spec.ts',
  'src/composables/__tests__/useSmsCountdown.spec.ts',
  'src/composables/__tests__/useTurnStop.spec.ts',
  'src/config/__tests__/kbFileTypes.spec.ts',
  'src/config/__tests__/shortcutCatalog.spec.ts',
  'src/i18n/__tests__/messageSyntax.spec.ts',
  'src/utils/__tests__/agentResultMarkdown.spec.ts',
  'src/utils/__tests__/apiError.spec.ts',
  'src/utils/__tests__/budgetWarning.spec.ts',
  'src/utils/__tests__/captchaCspConsistency.spec.ts',
  'src/utils/__tests__/checkpointPlanDigestSource.spec.ts',
  'src/utils/__tests__/dailyQuote.spec.ts',
  'src/utils/__tests__/dailyQuoteLocale.spec.ts',
  'src/utils/__tests__/datetime.spec.ts',
  'src/utils/__tests__/fileName.spec.ts',
  'src/utils/__tests__/kbCitation.spec.ts',
  'src/utils/__tests__/kbUsage.spec.ts',
  'src/utils/__tests__/mediaUrlCache.spec.ts',
  'src/utils/__tests__/mediaUrlRetry.spec.ts',
  'src/utils/__tests__/pdfWorker.spec.ts',
  'src/utils/__tests__/rateLimitBackoff.spec.ts',
  'src/utils/__tests__/redact.spec.ts',
  'src/utils/__tests__/replaySafety.spec.ts',
  'src/utils/__tests__/safeAttachmentUrl.spec.ts',
  'src/utils/__tests__/sessionAgent.spec.ts',
  'src/utils/__tests__/sessionMarkdown.spec.ts',
  'src/utils/__tests__/skillUsage.spec.ts',
  'src/utils/__tests__/staleGuard.spec.ts',
  'src/utils/__tests__/streamId.spec.ts',
  'src/utils/__tests__/streamReattach.spec.ts',
  'src/utils/__tests__/tallyCache.spec.ts',
  'src/utils/__tests__/toolFamily.spec.ts',
  'src/utils/__tests__/toolList.spec.ts',
  'src/utils/__tests__/uploadIdentity.spec.ts',
  'src/views/__tests__/SchemaMismatchWatch.spec.ts',
  'src/views/admin/__tests__/platformOwnerNav.spec.ts',
  'src/views/media/__tests__/MediaContextMenu.spec.ts',
  'src/views/media/__tests__/clipboard.spec.ts',
  'src/views/media/__tests__/dialogs.spec.ts',
  'src/views/media/__tests__/dropUpload.spec.ts',
  'src/views/media/__tests__/menuModel.spec.ts',
  'src/views/media/__tests__/properties.spec.ts',
  'src/views/media/__tests__/selection.spec.ts',
  'src/views/media/__tests__/shortcuts.spec.ts',
  'src/views/sessionmap/__tests__/streamPreview.spec.ts',
  'src/views/sessionmap/__tests__/useSessionMapGraph.spec.ts',
]

/** 需要 DOM 但不做模块替换的用例：jsdom + 复用模块图（56 个）。 */
export const SHARED_DOM_TESTS: readonly string[] = [
  'src/api/__tests__/mediaSignLifecycle.spec.ts',
  'src/components/__tests__/CallChainTimeline.caps.spec.ts',
  'src/components/__tests__/CallChainTimeline.windowing.spec.ts',
  'src/components/__tests__/CaptchaWidget.provider.spec.ts',
  'src/components/__tests__/CaptchaWidget.spec.ts',
  'src/components/__tests__/ImageViewer.spec.ts',
  'src/components/admin/__tests__/AdminUI.spec.ts',
  'src/components/agent/__tests__/SubagentRunCard.spec.ts',
  'src/components/chat/__tests__/AskCard.spec.ts',
  'src/components/chat/__tests__/ChatHealthPanel.spec.ts',
  'src/components/chat/__tests__/ChatReferenceDock.spec.ts',
  'src/components/chat/__tests__/ChatStatusBar.spec.ts',
  'src/components/chat/__tests__/chatPrefill.spec.ts',
  'src/components/chat/__tests__/ContextLayers.spec.ts',
  'src/components/chat/__tests__/ContextRing.spec.ts',
  'src/components/chat/__tests__/KnowledgeBadge.spec.ts',
  'src/components/chat/__tests__/MessageItem.spec.ts',
  'src/components/chat/__tests__/MessageList.fold.spec.ts',
  'src/components/chat/__tests__/MessageList.rail.spec.ts',
  'src/components/chat/__tests__/MessageList.selection.spec.ts',
  'src/components/chat/__tests__/MessageList.spec.ts',
  'src/components/chat/__tests__/MessageList.windowing.spec.ts',
  'src/components/chat/__tests__/PlanApprovalCard.spec.ts',
  'src/components/chat/__tests__/ReasoningBlock.spec.ts',
  'src/components/chat/__tests__/SubAgentApprovalCard.spec.ts',
  'src/components/chat/__tests__/TodoPanel.spec.ts',
  'src/components/chat/__tests__/ToolCallCard.spec.ts',
  'src/components/chat/__tests__/codeHighlighter.spec.ts',
  'src/components/chat/__tests__/failedOutbox.spec.ts',
  'src/components/chat/__tests__/mermaidSanitize.spec.ts',
  'src/components/chat/__tests__/transcriptFolds.spec.ts',
  'src/components/common/__tests__/ErrorBoundary.spec.ts',
  'src/components/common/__tests__/LanguageSwitcher.spec.ts',
  'src/components/common/__tests__/MarqueeText.spec.ts',
  'src/components/plugins/__tests__/PluginSurface.spec.ts',
  'src/components/settings/admin/__tests__/DataPanel.spec.ts',
  'src/components/settings/admin/__tests__/MailPanel.spec.ts',
  'src/components/shell/__tests__/LockScreen.spec.ts',
  'src/components/shell/__tests__/TitleBar.spec.ts',
  'src/composables/__tests__/useKeyboardShortcuts.spec.ts',
  'src/composables/__tests__/useMediaClipboard.spec.ts',
  'src/composables/__tests__/useOnboardingTour.spec.ts',
  'src/composables/__tests__/usePanelCollapse.spec.ts',
  'src/composables/__tests__/useProject.spec.ts',
  'src/composables/__tests__/useProjectWorkspace.spec.ts',
  'src/composables/__tests__/useTabbedQuery.spec.ts',
  'src/composables/__tests__/useTodoPanel.spec.ts',
  'src/router/__tests__/progress.spec.ts',
  'src/stores/__tests__/device.spec.ts',
  'src/stores/__tests__/typography.spec.ts',
  'src/utils/__tests__/clipboard.spec.ts',
  'src/utils/__tests__/privateStorage.spec.ts',
  'src/utils/__tests__/quickAsk.spec.ts',
  'src/utils/__tests__/shareLink.spec.ts',
  'src/utils/__tests__/uiSounds.spec.ts',
  'src/views/sessionmap/__tests__/forkDialog.spec.ts',
]

/** 其余全部（含所有 `vi.mock` 用例）：由 config 通配符自动匹配，jsdom + 每文件隔离。 */
