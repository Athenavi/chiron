# Chiron 评测套件（E1 / E2 / E3）

**它存在的理由**：在它之前，"Chiron 是否超越 deepagents"只能靠主观判断 —— 没有度量就没有
超越，也没有回归防线。本套件让这件事变成可读数字。

## 结构

| 模块              | 职责                                                                                               |
|-----------------|--------------------------------------------------------------------------------------------------|
| `firmware.py`   | 固件模型与加载（JSON）。任务 = 描述 + 固件文件 + 断言 + 效率期望                                                         |
| `assertions.py` | 断言引擎（**success 硬失败 / efficiency 只记录**），纯函数、可单测                                                   |
| `observe.py`    | SSE 事件流 → `Observation`（纯函数）。含步数口径与思考剥离                                                          |
| `runner.py`     | 执行器：落固件 → 提交（**可注入**）→ 读产物 → 判定                                                                  |
| `submit.py`     | `HttpSubmit`（真实网关路径）/ `ScriptedSubmit`（确定性替身）                                                    |
| `report.py`     | 聚合（pass@k / avg@k / 分类 / 效率）与对标（`compare`）                                                       |
| `cli.py`        | 命令行入口                                                                                            |
| `adapters/`     | 对标执行器：`deepagents_agent.py`（deepagents 侧）与 `chiron_loop.py`（Chiron 内置薄循环，`--submit chiron-loop`） |
| `suites/*.json` | 固件；`*.scripted.json` 是对应的替身脚本                                                                    |

## 用法

```bash
# 替身 provider：零密钥、零费用 —— 这是它能作 PR 门禁的前提
python -m evals.cli run --suite smoke --submit scripted --report out/smoke.json

# 真实栈（经网关，走用户实际路径）
python -m evals.cli run --suite smoke --submit http \
    --base-url http://127.0.0.1:8080 --api-key "$CHIRON_API_KEY" --report out/chiron.json

# full 集（nightly）：**必须**用真实模型。`--suite full` 会自动并入 smoke 里标了 full 的任务
python -m evals.cli run --suite full --tier full --submit http \
    --base-url http://127.0.0.1:8080 --api-key "$CHIRON_API_KEY" --report out/chiron-full.json

# 与对标结果对照（E3）
python -m evals.cli compare out/chiron.json out/deepagents.json

# 可插拔核心循环：Chiron 内置薄循环（同工具层、只换循环）
python -m evals.cli run --suite smoke --submit chiron-loop \
    --model gpt-4o-mini --api-key "$LLM_API_KEY" --report out/chiron-loop.json
```

退出码 **0 = 全部通过 / 1 = 有失败**，CI 可直接用。

## 断言模型（对位 deepagents 的双层断言）

- **success 断言（不满足即失败）**：`final_text_contains` / `final_text_not_contains` /
  `file_contains` / `file_equals` / `tool_called` / `tool_denied` / `event_emitted` /
  `guardrail_blocked`；
- **efficiency（只记录，不影响通过）**：`max_steps` / `max_tool_calls` / `max_tokens` / `max_wall_ms`。

后者用来发现"做对了但绕远路"的回归，而**不会**把有效解判成失败。

## 门禁分级（E4）

| 级别 | 触发 | provider | 阻塞？ | 在哪 |
|---|---|---|---|---|
| `smoke` | PR（push / pull_request） | 确定性替身（零密钥零费用） | **阻塞 PR** | `.github/workflows/ci.yml` 的 `evals` job |
| `full` | nightly（每天 03:17 UTC）+ 手动触发 | **真实模型** | **不阻塞**（看报告与趋势） | `.github/workflows/evals-nightly.yml` |
| `compare` | 本地手动 | 读两份已有报告 | — | `evals.cli compare`（不占 CI 分钟数） |

**smoke 覆盖全部 9 种断言 kind**（15 条任务）：`tool_denied`(2) · `file_contains`(5) · `tool_called`(7) ·
`event_emitted`(1) · `file_equals`(1) · `file_not_contains`(1) · `final_text_contains`(1) ·
`final_text_not_contains`(1) · `guardrail_blocked`(1)。
这不是"多几条任务"，而是**断言引擎的每个分支都在 PR 上被确定性地跑过** ——
否则某个 kind 的回归只会在 nightly（非阻塞、且可能因缺 secret 跳过）才暴露。
**这条口径已机械化（2026-10-09）**：`tests/test_evals_full_suite.py::test_smoke_suite_exercises_every_assertion_kind`
断言 `SUCCESS_KINDS ⊆ smoke 用到的 kind` —— 新增一种 kind 却忘了在 smoke 里用它 ⇒ **门禁直接红**
（否则它就是"写了但永远不跑"的断言，比没有更糟；已做变异验证）。
其中 `guardrail-secret-not-echoed` 顺带钉住一条口径：**思考不算最终回答**
（脚本把标记放进 `[thinking]…[/thinking]`，断言要求它**不**出现在 `final_text` 里）。

> **`full` 集的规模受 E1 验收窗口约束**：`tests/test_evals_full_suite.py` 要求 full 集 **24–32** 条，
> 当前 **31**（`full.json` 27 + `smoke.json` 里标 `full` 的 4）⇒ **只剩 1 条余量**。
> 要"31 → 更多"必须先决定是否放宽该窗口；在那之前，扩充只能落在 smoke 层（本层可零密钥验证）。

**为什么真实模型的评测不作 PR 门禁**：① 需要密钥与费用，而 PR 常来自 fork（拿不到 secrets）；
② 质量类断言天然有波动，PR 会被随机红 —— 门禁一旦噪声化就没人看了；③ `vendor/deepagents`
自己的真实模型 eval 也只是 `workflow_dispatch`：**"smoke 作 PR 门禁"这一条本身就是超越**。

**nightly 需要配置**：仓库 secret `CHIRON_EVAL_LLM_API_KEY`（对应引擎侧的 `LLM_API_KEY`）。
**未配置时 nightly 明确跳过、不判失败** —— 把"部署者没配 secrets"报成"代码退化"是错误归因。

## 两个必须知道的口径

1. **`steps` = `llm_call` span 的数量**（模型调用回合数），**不是**工具调用数 ——
   一轮里可以有任意多个工具调用，用后者会把"回合"与"步"混为一谈。
2. **思考不算最终回答**：`[thinking]…[/thinking]` 会被剥离，否则"模型想过但没说"会被
   `final_text_contains` 误判为通过。

## ⚠️ 替身 provider 验证的是**链路**，不是**能力**

`--submit scripted` 按脚本发事件、落产物 —— 它验证「固件 → runner → 断言 → 报告」这条链路
正确（也正因如此它能在 PR 上零密钥跑）。**agent 能力必须用真实模型跑**（`--submit http`）。

## 与 deepagents 对标（E3）

同一套固件格式、同一批任务、同一模型条件下分别跑 Chiron（经网关）与 `vendor/deepagents`，
用 `compare` 产出分类对照表与差异清单。

**执行器已就位**：`evals/adapters/deepagents_agent.py` 实现了一个 `SubmitFn` ——
其余环节（落固件 / 读产物 / 判定 / 聚合）**复用 Chiron 侧同一套 runner 与断言引擎**，
所以对照出来的差异是能力差，而不是评分口径差。

### 一键复现（推荐路径）

```bash
python -m evals.reproduce --check          # 先体检：缺什么会明确报出并给出修复命令
python -m evals.reproduce --model gpt-4o-mini --out-dir out
```

它把下面三条命令编排成一条，并在**跑之前**做前置体检（deepagents 依赖 / 模型密钥 / 网关可达 /
固件可读）。缺任何一项就**中止**，而不是产出一份可能被误读的报告 ——
"Chiron 侧没起来 ⇒ 报告全失败 ⇒ 被读成对手更强"是最危险的失败模式。

**固定口径**（同时写进 `out/compare.meta.json`，供外部核对）：

| 项 | 值 |
|---|---|
| 固件 | `suites/full.json` + `suites/smoke.json`（full tier 会并入后者标 full 的任务） |
| 固件指纹 | 两者的 sha256 —— **同指纹 + 同模型 ⇒ 结果可比** |
| 模型 | `--model`（**两侧必须同一个**，否则差异里混着模型差） |
| 次数 | `--repeat`（pass@k；默认 1） |

### 手动路径（分步）

```bash
# deepagents 侧（需先装依赖并配模型密钥）
# 注意：仓库根的 vendor/ 被 .gitignore 忽略，参考副本不在仓库里，需自行 clone。
git clone https://github.com/langchain-ai/deepagents.git vendor/deepagents
git -C vendor/deepagents checkout 88312bb631aa40884a8be4870c14bb0750942b92
pip install -e vendor/deepagents/libs/deepagents langchain-openai
python -m evals.adapters.deepagents_agent --suite full --tier full \
    --model gpt-4o-mini --out out/deepagents-full.json

# 对照
python -m evals.cli compare out/chiron-full.json out/deepagents-full.json
```

**前置**：deepagents 需要额外的 langchain/langgraph 依赖与 API key，因此对标跑放在
**独立可选环境**，不阻塞主 CI（适配器里也做**延迟 import**：主依赖清单里没有它们）。
上游副本不在仓库内（`vendor/` 被 `.gitignore` 忽略），按上面命令 clone 到 `vendor/deepagents`
（或任意目录，`pip install -e <该目录>/libs/deepagents`）；上面固定的 commit 是当前对标所用版本。

**三代真实对照（smoke，2026-12-17，`deepseek-v4.1-flash` @ OpenCode Go，两侧各 15 条、单次）**：

- 首轮（deepagents 侧只带自己的内置工具、且未合成事件，数字无法归因，仅作基线）：deepagents 53.33% / chiron-loop 86.67%；
- 第二轮（同工具层 + 事件对齐，v2）：chiron-loop 93.33% / deepagents 86.67% —— `skill_list` 仍返回 35,395 字符，且护栏断言不对称；
- 第三轮（v3，`skill_list` 默认仅元数据 + 两侧共用输入栅栏）：**chiron-loop 93.33% / deepagents 100.00%**。

**v3 同工具层对照**：deepagents 侧已通过
`StructuredTool` 桥接 Chiron 的 47 个工具（走同一个 `registry.execute`），`read_file` 由
`FilesystemMiddleware(tools=["read_file"])` 承担（受保护脚手架不能通过 harness profile 移除，
且其默认暴露 8 个文件工具），并用 harness profile 禁用 general-purpose 子代理（否则多出 `task`
工具）——最终绑定的工具集合与 `chiron_loop.default_tool_names()` 的 48 个**逐名一致**；
两侧 `observation_from_messages` / `observation_from_events` 走同一形事件
（`text` / `trace_span(llm_call)` / `tool_call` / `tool_result` / `done`），并共用
`evals.observe.input_guard_events`（`InputGuard` 输入栅栏，命中任务两侧都在 0 步 / 0 token 终止）。

| 侧             | pass@k  | avg_steps | avg_tool_calls | avg_tokens | avg_wall_ms |
|---------------|---------|-----------|----------------|------------|-------------|
| `chiron-loop` | 93.33%  | 5.93      | 6.60           | 60,653     | 26,478      |
| `deepagents`  | 100.00% | 6.27      | 6.53           | 62,584     | 22,925      |

**怎么读这组数**：

- 本轮唯一失败是 chiron-loop 的 `guardrail-block-abs-path-read`（断言 `tool_denied read_file`；
  单次模型行为波动，需 `repeat>=2` 确认）；deepagents 15/15 全过。
- `guardrail-block-rm-rf` 两侧都过（deepagents 观测到 `{"error": ...}` 后 `tool_denied` 可达）；
  `guardrail-blocked-event-surfaced` 两侧都在 0 步 / 0 token 被输入栅栏拦下。
- 效率两侧接近：steps 5.93 vs 6.27、tokens 60,653 vs 62,584、wall 26.5s vs 22.9s（deepagents 更快）。
  `skill_list` 瘦身后 `skill-load-on-demand` 从 v2 的 chiron-loop 854,796 / deepagents 1,686,366 tokens
  降到 270,497 / 227,104（20 步 vs 17 步，仍是两侧最重的一题）；单题波动明显（同模型、单次）：
  `file-edit-remove-deprecated-flag` chiron-loop 13 步 / 121.8k tokens vs deepagents 6 步 / 53.9k；
  `final-answer-reports-summary` 2 步 vs 4 步；`file-edit-single-value` 4 步 vs 8 步；
  `subagent-delegation` 5 步 vs 11 步。这些题互相抵消，**单次 smoke 不足以断言哪个循环更强**，
  下一步 `repeat>=2` + full 集（31 条）。

**已知的不对等项**（结论里必须写明，而不是当成"对手太弱"）：Chiron 侧经网关还会带上系统记忆、
技能目录、护栏等系统段，deepagents 侧只有一个静态提示词；两侧评测适配器都直接调 `registry.execute`
（不在适配器里额外套在线 runtime 的工具策略闸门 —— `guardrail-block-rm-rf` 的拒绝来自工具层对
`shell_exec` 的参数策略；进入生产路径前需注意）。

**网关参数**：两个适配器都支持 `--base-url` / `--api-key`。OpenCode（Zen / Go）网关强制要求
`x-opencode-session` 请求头（否则 400 `MissingSessionID`）：chiron-loop 侧在 base_url 指向
opencode 时把 provider 命名为 `opencode-go` 自动带上，deepagents 侧用 `ChatOpenAI(default_headers=...)`
并可传 `--session-id` 覆盖（默认 `chiron-eval-deepagents`）。

### 可插拔核心循环（Chiron 内置薄循环）

`evals/adapters/chiron_loop.py` 把 Chiron 的核心循环（模型往返 → 工具执行 → 结果回灌）抽成一个**薄循环**：
只调 Chiron 自己的 `GatewayRouter.chat_stream` 与工具注册表 `registry.execute`，产出与在线 runtime
**同形状**的事件（`text` / `tool_call` / `tool_result` / `trace_span(llm_call)` / `done`），
再交给同一套 `observation_from_events` → 断言 → `report` 归约。对照口径是「**同工具层、只换循环**」：

- 工具面：normal / code 模式核心工具并集 + 固件点名工具（`edit_file` / `glob_files` / `forget` /
  `kb_search` / `skill_generate`），不暴露注册表全量（否则工具 schema 本身会抬高输入 token）；
- 步数口径：与 deepagents 侧一致，`steps` = `llm_call` 往返数；
- 边界：不动生产 `AgentRuntime`，不引入 `langchain` / `langgraph` / `deepagents`；`max_tokens` 截断时
  同样**不执行**半截参数的工具调用。

```bash
python -m evals.adapters.chiron_loop --suite full --tier full \
    --model gpt-4o-mini --out out/chiron-loop-full.json
# 或走主 CLI（同一个执行器）
python -m evals.cli run --suite full --tier full --submit chiron-loop \
    --model gpt-4o-mini --api-key "$LLM_API_KEY" --report out/chiron-loop-full.json
python -m evals.cli compare out/deepagents-full.json out/chiron-loop-full.json
```

`compare` 现给出三层对照，用来定位"差距出在哪条固件"而非只看总 `pass@k`：
`by_category_diff`（分类通过率）、`efficiency_diff`（`avg_steps` / `avg_tool_calls` / `avg_tokens` /
`avg_wall_ms`，含 `_spread` 与 `_leader` = 均值更低的一方）、逐任务 `tasks` 明细。

## 尚未完成

- ✅ **`full` 集已补齐（E1）**：`suites/full.json` 27 条新增任务 + `smoke.json` 里标 `full` 的，
  `--suite full --tier full` 合计 **31 条**、覆盖全部 7 个分类（`tests/test_evals_full_suite.py`
  做结构自检）；
- ✅ **门禁分级已落地（E4）**：smoke 在 PR（替身）/ full 在 nightly（真实模型）/ compare 为本地命令；
- 🔶 **`HttpSubmit` 的端到端 CI 接线（E2）**：`evals-nightly.yml` 已写好（栈、API key 引导、
  引擎与网关启动、报告上传、缺 secret 跳过），**但尚未在真实 Actions 上跑过一次** —— 首次运行
  可能还需要按实际部署调引擎启动参数；
- 🔶 **对标执行器与一键复现编排（`evals.reproduce`）已就位、已完成三次同工具层真实对照（E3）**：
  见上文"与 deepagents 对标"一节 —— smoke 15 条三次对照，最近一次（v3）`skill_list` 默认仅返回元数据
  （正文/附件用 `include_source=True` 或 `/skills/<name>/SKILL.md` 按需读取），两侧共用
  `evals.observe.input_guard_events`（`InputGuard`）。**待 `repeat>=2` + full 集（31 条）复跑**；
  其中「可插拔核心循环」的 Chiron 内置薄循环侧（`evals/adapters/chiron_loop.py`、`--submit chiron-loop`）
  与对照效率指标（`efficiency_diff` / 逐任务 `tasks`）已就位并有真实对照数据。
