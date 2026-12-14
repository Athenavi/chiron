# 交接文档：Reasonix 差距追赶

> 分支：`faster` · 最后更新：2026-12-08
> 参照物：`tmp/deepseek-reasonix`（已停维护，最终版 v2.61.0，**仅供设计借鉴**）

本文件**只记未完成项**。已完成的部分（#2 内联代码、#4 签名、#5 P0→P3 含前端审批入口、
#6 成本下发、#8 rewind、#10 OAuth 主链路、HTTP MCP 传输批次）均已提交，细节看代码与
`git log`；#5 的未落地项为零，此后新增工作一律记在 [`plan.md`](plan.md)。

## 一、硬约束（接手先读）

- Reasonix **已停止维护**：只借设计，不抱「追赶上游」的心态。
- **子 agent 报「完成」不等于可运行**：合并前必须跑 `ruff` / `go build` / 真实用例，
  留半成品比不做更糟。#5 期间出现过两次「调用不存在的方法」。
- **针对性测试跑绿 ≠ 可合并**：合并前跑三侧**全量**回归。
- 删文件/改结构后要连带检查以「文件清单」为输入的门禁：`check_source_encoding.py`
  用 `git ls-files` 枚举，删目录后会立刻报「无法读取」。
- 跨语言一致性靠脚本断言，不靠自觉：`check_tool_policy_parity.py`、
  `check_ci_gates.py`、`tests/test_tool_policy_coverage.py`。**不许改解析规则迁就漂移。**
- 前端外部链接用普通 `<a>`，由主进程 `setWindowOpenHandler` / `will-navigate` 处理，不走 IPC。
- 日志不得含指纹/凭据（`_log_label()`）；OAuth 错误只回显 `error` / `error_description`。

## 二、未完成项

### 只剩三项；#5 已全链闭环

#5（Host 侧判定权 P0→P3 + 前端审批入口 + 未验证目标的实时/历史留痕）已全部落地。
以下三项彼此独立，按风险与工作量排序。

### #10 打磨：OAuth 的两处已知局限（已完成）

链路已通（Python `app/mcp/oauth*.py` + Go `internal/api/plugin_oauth.go` + 前端徽标）。

**已完成（撤销）**：按 RFC 7009 调授权服务器的 revocation 端点（access + refresh 都撤），
再删本地；远端失败也删本地，并用 `remote` 三态（`revoked` / `local_only` /
`remote_failed`）如实告知前端 —— 不再出现「本地说撤销了、第三方还活着」的误导。

**已完成（state 存储）**：Go 侧 `oauth_state.json` 改为可插拔后端（`internal/api/plugin_oauth_state.go`）：
`db.Redis` 存在时走 Redis，多副本下回调落在任一副本都能消费 state；Redis 不可用时回退
文件实现，单机行为与改动前一致。两处语义要点：写入用 `SET NX EX`（同名 state 不静默覆盖，
否则先到的回调会拿到后写的归属）；消费用 Lua 单命令 `GET`+`DEL` 原子完成（裸 `GET`+`DEL`
会让并发回调都读到同一 state，等于一次 code 可用两次）。Redis 故障时 fail-closed 并告警，
不伪装成「state 无效」。回归：`internal/api/plugin_oauth_state_test.go`。

**已完成（pending 存储）**：Python 侧 `mcp_oauth_pending.json` 同样改为可插拔后端
（`app/mcp/oauth_flow.py`）：配了 `redis_url` 走 `RedisPendingStore`，否则沿用文件实现。
两个要点与 Go 侧一致：`take` 用 Lua 单命令 GET+DEL 原子消费；过期交给 Redis 的 `EX`，
不再依赖「下次写入时扫全量清理」（多副本下每台只清理自己写过的那份，漏清的恰是最常见
路径 —— 用户点了授权却不回跳）。键为 `oauth:pending:{user_id}:{state}`，经 `rkey()` 加前缀。
回归：`tests/test_mcp_oauth_flow.py`（用 fakeredis 覆盖跨实例可见、原子消费、TTL、字段往返）。

要点：整条 OAuth 链路本就是同步的（`oauth.py` 用 `httpx.Client`、路由是同步 `def`），
所以直接用同步 `redis.Redis` 即可，**不需要异步化**。

### #1 出网传输层约束（工作量大，高风险，单独立项）

`network=offline` 只是工具级拦截（`NETWORK_TOOL_NAMES`，见 `app/isolation_policy.py`），
沙箱内子进程**没有出网边界** —— `python -c "urllib.request.urlopen(...)"` 是现成绕过路径。

**设计已归档**：P0 已落地（`9e02098`），剩余 P1/P2 见 [`plan.md`](plan.md) 的 EG-1 / EG-2。要点：

- 现状证据：`sandboxed_env()`（`sandbox.py:218`）的 allow 集合既不含代理变量，也不含
  `isolation_network_policy` ⇒ 子进程里 `env_is_offline()` 恒为 False，兜底判定永远
  "undetermined"。隔离档位中只有 `container` 有 `--network none`，而它是**完全断网**、
  没有白名单通路；`low_il` 只管写不管网络。
- 参考实现的强制力来自「OS 沙箱只留 loopback 一个出口」，**本项目没有这个前提**。
  所以 Windows 上能做的是**协作式**出口代理（P1），必须明说它绕得过去，不能用
  「已隔离」措辞。
- 动代码前需先定：默认方向（拒绝优先 vs 放行优先）、是否接受「Windows 只有协作式」、
  是否需要逐条询问。

**先确认设计，不要顺手改。**

### #9 进程外扩展运行时（工作量大，单独立项）

三种互不相通的清单（部署级 `extensions.json`、内置 `manifest.json`、市场 catalog item），
部署扩展是进程内 `import`，插件无法贡献 tool/provider/interceptor/theme。

**设计已归档**：P0/P1 已落地；EXT-3（部署级 `version` 语义）已决策为「部署级无版本是刻意选择」而关闭，剩余 P2 与 EXT-1 / EXT-2 见 [`plan.md`](plan.md)。要点：

- 三种清单的差异是**结构差异**不是措辞差异：部署级无版本概念、内置用版本化目录 +
  `sha256`、市场 `Version` 只是展示字段。只有部署级会**执行代码**（`extensions.py:136`）。
- 「来源不可自报」这条正确范式目前**只存在于市场侧**（`catalog.go:94-96`：`Source`
  由加载层填写），要推广到全部三种。
- **统一清单只能统一描述，统一不了能力**：provider 是 `check_tool_policy_parity.py`
  断言的静态常量、interceptor 在信任边界内、theme 属前端 —— 写进 `provides` 而引擎
  无登记点时必须启动期报错，不能静默忽略。
- P2 进程外运行时必须等 #1 的 P1 落地，否则等于给扩展开一条无策略的出口。

前置依赖仍是统一清单契约，否则会设计成又一套私有协议。

## 三、改动 #5 时必须守住的三条（已实现，别破坏）

- **判定权在 host**：引擎只上报自己持有的凭据，不读存储、不自授权。
- **失效方向按语义定**：`goal` 读不到 fail-soft（重跑一轮）；`plan` 读不到 fail-closed
  （拒绝 `executing`），因为 plan 是「允许改代码」的授权。
- **裸 `GET`+`SET` 不叫 CAS**：审批走单条 Lua `Eval`，否则并发下两个请求都读到旧
  revision，「revision 不匹配即 409」形同虚设。

对应的前端入口（本轮新增）：`api/plan.ts` + `composables/usePlanApproval.ts` +
`components/chat/PlanApprovalCard.vue`，由 host 写入的 `plan_phase === 'awaiting_approval'`
触发。批准永远绑定**用户看到的 revision**，不回读；409 是「稿子变了」而非失败。

## 四、踩过的坑（会重复踩的）

**PowerShell + 中文**：`check_source_encoding.py` 禁止 BOM，所以不能靠加 BOM 修 PS 5.1
乱码。无 BOM 的 UTF-8 `.ps1` 在 PS 5.1 下按 **CP936** 解码：字符串字面量里的中文会吞掉
结尾引号，裸 LF 行尾会让注释里的中文吞掉下一行代码。修法：字符串字面量用 ASCII +
**CRLF** 行尾（中文注释可保留），改完用 `[Parser]::ParseFile` 在 PS 5.1 下复验。

**Windows MAX_PATH**：pytest 不加 `--basetemp=C:/pt/x` 会顶到 MAX_PATH，表现为随机
`Filename too long`。

**指纹不能进日志**：`pool._fingerprint` 含 `env`/`url` 后，日志必须走 `_log_label()`
（`safe_label(server)#sha256[:8]`），否则 userinfo/query 里的凭据会直接落盘。

**行尾**：Go 文件 = LF；`frontend-vue/**` 与 `python-engine/**`（含测试）= CRLF。
`git config core.autocrlf=true`，仓库无 `.gitattributes`。`gofmt -l` 对 CRLF 文件会误报，
判定真实格式要先 `sed 's/\r$//' f > $TMPDIR/chk_f && gofmt -l $TMPDIR/chk_f`。

**GBK 控制台**：门禁失败信息不要用 `⇒` 这类非 GBK 字符，否则失败路径本身抛
`UnicodeEncodeError`，把真实诊断盖掉。

## 五、常用命令

```bash
# Go
go build -mod=mod ./... && go vet -mod=mod ./... && go test -mod=mod ./internal/... -count=1

# Python（三个环境变量必需，缺了会在收集阶段整片报错）
cd python-engine
JWT_SECRET=dev-only-please-change-0123456789abcdef \
APP_SECRET=dev-only-please-change-0123456789abcdef \
INTERNAL_TOKEN=dev-only-please-change-0123456789abcdef \
python -m pytest tests -q -p no:cacheprovider \
  -m "not live and not integration and not network" \
  -n 4 --dist loadfile --basetemp=C:/pt/x

# 前端
cd frontend-vue && npx vitest run src --reporter=dot
cd frontend-vue && npx vue-tsc --noEmit

# 门禁自检 / 编码（make 不可用，直接调脚本）
python scripts/check_ci_gates.py && python scripts/check_source_encoding.py
python scripts/check_tool_policy_parity.py && git diff --check
```

**最近一次全量基线**（可作为对照）：Go `./internal/...` 全 ok；Python `5685 passed,
1 skipped`；前端 `238 files / 2321 passed | 2 expected fail`；两侧 lint/类型/门禁全通过。

## 六、下一步（按顺序）

1. **#10 两处打磨**：按部署形态决定要不要做（单机可跳过）。
2. **#1 / #9**：设计先行，各自单独立项，不要顺手改。

仍未做的验证：4 条 live Redis CAS 用例当前 SKIP（本机无 Docker）；三侧合并到单次发布
尚未演练。
