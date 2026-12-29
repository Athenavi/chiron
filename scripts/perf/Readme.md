# scripts/perf — 旧版 vs 新版性能基线采集

本目录是 PRD §4.4 要求的「端到端采集」脚本，是仓库最终保留的少数 `scripts/` 之一（§11.4）。
目标：**同机、同数据集、同操作脚本**下把旧版（Electron + Go + Python + PG + Redis）与新
版（`chiron-desktop` 单进程）的数采出来，写入 `reports/perf-*.json`，供 CI 做 >5% 回归拦截。

本目录只负责「采集」与「模板」，不判定达标：结论由 `reports/perf-baseline.md`（M7 对照报告）
按本目录 `reports/perf-baseline-template.md` 的口径填写。

---

## 1. 文件清单

| 文件 | 用途 | 运行环境 |
| --- | --- | --- |
| `Measure-Desktop.ps1` | 桌面端：冷启动、热启动、进程树 RSS、进程数、采样明细 | PowerShell 5.1 / 7+（Windows） |
| `Measure-Gateway.ps1` | 网关回环压测：吞吐、P50/P95/P99 延迟、错误率 | PowerShell 5.1 / 7+（Windows） |
| `bench_http.py` | 同上的 Python 标准库实现（无第三方依赖，跨平台） | Python 3.11+ |
| `Readme.md` | 本文件：口径、步骤、字段、局限 | — |

配套模板（不在本目录）：

- `reports/perf-baseline-template.json` — 汇总报告 JSON 结构（旧版/新版各一份取值）。
- `reports/perf-baseline-template.md` — 旧版 vs 新版对照报告模板（含 PRD §4.2 目标值）。

`Measure-Gateway.ps1` 与 `bench_http.py` 是**同类工具的二选一实现**，输出同一组字段，用
`implementation` 字段区分：

- `bench_http.py`（首选）：CI、Linux、任何带 Python 3.11+ 的机器都能跑，并发不受 PowerShell
  管线开销限制。字段与 PS 版严格一致。
- `Measure-Gateway.ps1`：采集机只有 PowerShell（例如干净的 Windows 桌面环境）时用。并发用
  RunspacePool + 每 worker 一个 `HttpClient`（keep-alive）实现，因为
  `ForEach-Object -Parallel` 只有 PowerShell 7 才有，5.1 会直接报错。
- **两者必须用同一个分位数公式**（nearest-rank，见 §6），任何一侧改动都要同步另一侧，否则
  旧版/新版对比不成立。

---

## 2. 编码与运行约定

- 两个 `.ps1` **必须保持纯 ASCII**：Windows PowerShell 5.1 会把无 BOM 的 `.ps1` 按 CP936 解码，
  非 ASCII 字符串字面量会吞掉自己的结束引号，整脚本语法崩。`scripts/check_source_encoding.py`
  又禁止为了绕过而加 BOM（仓库规定「不带 BOM 的 UTF-8」）。所以脚本里只用 ASCII 引号与英文
  提示，中文只出现在本 Readme 和模板里。
- 脚本都不访问外网、不改系统设置：只做本机进程/CIM 查询与本机回环 HTTP。
- 产物 JSON 一律 **UTF-8 无 BOM**（PS 侧用 `New-Object System.Text.UTF8Encoding($false)` +
  `[System.IO.File]::WriteAllText`，不能用 `Set-Content -Encoding UTF8`，5.1 会写 BOM）。
- 所有失败路径都用 `Stop-WithError`（写 `[perf] ERROR:` 到 stderr 后 `exit 2`）或 `Write-Warning`，
  不留静默失败。

---

## 3. 测量口径总表（对应 PRD §4.2 / 附录 B）

「自动化」列：`自动` = 本目录脚本直接产出；`微基准` = `rust/crates/chiron-bench`（criterion，
PRD §4.4）；`手动/UI 驱动` = 需要人工或 UI 自动化脚本操作界面后读取埋点，本目录只给字段与口径。

| PRD §4.2 指标 | 字段（模板 JSON） | 口径（怎么测） | 新目标 | 自动化 |
| --- | --- | --- | --- | --- |
| 桌面冷启动 | `cold_start_ms` | 进程创建 → 主窗口可交互。新版/旧版外部都用 `Measure-Desktop.ps1`（`Start-Process` 前起 `Stopwatch`，轮询 `MainWindowHandle -ne 0`）；应用内埋点（旧版 Electron 日志 `did-finish-load`；新版 `tracing` 进程入口 → 主窗口首帧可交互）作为交叉校验 | ≤1.5s | 自动（外部）/手动（内部埋点） |
| 热启动 / 唤起窗口 | `warm_start_ms` | 关闭后立即第二次启动到窗口可交互（`-WarmStart`）；单实例 hand-off 唤起不在此脚本内 | ≤300ms | 自动 |
| 稳态常驻内存 | `rss_mb_median` / `rss_mb_max` | 空载 + 打开 1 个会话，采样窗口内整棵进程树 RSS 之和的中位数/最大值 | ≤150MB | 自动 |
| 常驻进程数 | `process_count_peak` | 同一采样窗口内进程树节点数峰值 | 1（新版） | 自动 |
| 空闲 CPU | —（未进模板） | 无流式回合、窗口在前台，`Get-Counter '\Process(*)\% Processor Time'` 或任务管理器 60s 均值；采样脚本池不含此项，按附录 B 手工记录 | ≤0.5% 单核 | 手动 |
| 安装包体积 | `installer_size_mb` | 安装器文件字节数（未压缩的 `.msi`/`.exe` 产物） | ≤40MB 且较旧版降 ≥80% | 手动（`Get-ChildItem -Length`） |
| 安装耗时 / 升级 | `install_time_s` / `upgrade_time_s` | PowerShell `Measure-Command` 包住安装器静默安装；升级 = 在已装旧版上装新版 | ≤15s / ≤10MB | 手动 |
| 页面切换 | `page_switch_p99_ms` | Chat ↔ Workbench ↔ 设置，切到首帧，P99 | P99 ≤16ms | 手动/UI 驱动（旧版 Chrome DevTools/Performance，新版 gpui-kit 帧计时或 tracing） |
| 长转录滚动 | `transcript_scroll_fps` | 10,000 条消息 / ~50MB 转录稳定滚动帧率与 P99 帧耗时 | 120 FPS，P99 帧 ≤8.3ms | 手动/UI 驱动 |
| 流式 token 追加 | `stream_frame_p99_ms` | 单帧增量渲染耗时（Markdown 增量 + 自动贴底） | 单帧 ≤2ms，P99 帧 ≤8.3ms | 手动/UI 驱动 + 埋点 |
| 大文件打开 | `large_file_open_ms` | 10MB / 200K 行文件打开到可编辑 | ≤300ms | 微基准 + UI 驱动 |
| 单键输入 | `editor_keystroke_p99_ms` | 200K 行 + syntect 高亮下的 P99 | P99 ≤8ms | 微基准 + UI 驱动 |
| 10MB 文本搜索 | `search_10mb_ms` | 有/无匹配两种情况分别记；取较慢者 | ≤50ms | 微基准 |
| 百万行表格 | `table_scroll_fps` | 1,000,000 行 `DataTable` 虚拟滚动帧率（排序耗时另记，≤300ms） | 120 FPS | 微基准 + UI 驱动 |
| 网关吞吐/延迟 | `gateway_rps` / `gateway_p99_ms` | 同机回环 `GET /v1/healthz`，固定并发与时长，P99 用合并样本 | ≥50k RPS，P99 ≤2ms | 自动 |
| 网关扇出 | `sse_fanout_p99_ms` | 1 事件源 → 1,000 订阅者扇出延迟 P99 | P99 ≤5ms | 手动/负载工具 |
| SSE 并发 | `sse_concurrent` | 同时保持的 SSE 连接数直到开始掉线 | ≥10,000 | 手动/负载工具 |
| 工具调度 | `tool_dispatch_p99_ms` | mock LLM 零延迟下，工具调度本地开销 P99 | P99 ≤2ms | 微基准（`chiron-bench`） |
| token 首字节额外延迟 | —（未进模板） | 引擎到 UI 首字节的本地额外开销（上游 LLM 时间单列） | P99 ≤1ms | 微基准 + 埋点 |
| 存储 P99 | `storage_write_p99_ms` / `storage_list_p99_ms` | 消息落库 P99 / 会话分页 P99 | ≤5ms / ≤20ms | 微基准（`chiron-store`） |

> 模板里没有出现的两项（空闲 CPU、token 首字节额外延迟）见上表口径，M7 对照报告如需填写，
> 先在 `reports/perf-baseline.md` 里补充并说明来源，再考虑扩展模板字段。

---

## 4. 旧版基线采集步骤

旧版是 Electron 桌面外壳 + 本地栈（Electron main/renderer/gpu/utility、网关、Python 引擎、
PostgreSQL、Redis、PageIndex 等），完整清单见 PRD §11.3 与 `docs/architecture.md`。

### 4.1 准备

1. 安装旧版到本机（干净机器/干净用户配置），首次初始化完成后退出一次，保证不是首次建库状态。
2. 人工确认能空载启动到主界面，打开 1 个会话（RSS 口径要求），关掉自动更新，窗口保持前台。
3. 记录元数据：`app_version`、`host`、`os`、`cpu`（`Get-CimInstance Win32_Processor | Select Name, NumberOfCores, NumberOfLogicalProcessors`）、
   `ram`、屏幕分辨率、是否有独显/核显。这些填进 `metadata`。
4. 关闭与测量无关的重负载（浏览器、IDE、Docker、Windows Update），可再跑一次空载基线确认噪声。

### 4.2 找到旧版安装产物路径

- Electron 打包产物：`-ExePath` 指向安装目录里的**主可执行文件**，典型为
  `C:\Users\<user>\AppData\Local\Programs\Chiron\Chiron.exe`（NSIS 安装）或
  `C:\Program Files\Chiron\Chiron.exe`（机器级安装）；Squirrel 安装形如
  `%LOCALAPPDATA%\Chiron\app-<version>\Chiron.exe`。用
  `Get-ChildItem "$env:LOCALAPPDATA\Programs","${env:ProgramFiles}" -Filter 'Chiron*.exe' -Recurse -Depth 3`
  确认实际路径与版本号。
- 也可以直接用安装器目录里的 `resources\app` 结构反查版本，但 `-ExePath` 只接受可执行文件。

### 4.3 进程树包含哪些旧进程（为什么统计整棵树）

用 `-IncludeNames` 显式列出旧栈的外部依赖，它们不一定都在主进程的子进程关系里：

```powershell
pwsh -File scripts/perf/Measure-Desktop.ps1 `
    -ExePath 'C:\Users\me\AppData\Local\Programs\Chiron\Chiron.exe' `
    -Label old -AppVersion '1.261229.0' `
    -IncludeNames 'Chiron.exe','node.exe','python.exe','postgres.exe','redis-server.exe','uvicorn.exe' `
    -SampleSeconds 15 -WarmStart `
    -OutputJson reports/perf-old-desktop.json
```

包含理由（PRD §4.2「整棵进程树 RSS 之和」）：

- 旧版把运行时分成了 Electron 多进程 + 本地 Go 网关 + Python 引擎 + PG + Redis + PageIndex。
  这些进程都是**用户装了 Chiron 之后才停留在机器上的成本**。只量 `Chiron.exe` 一个进程会把
  内存和进程数算少一个量级，旧版基线就不可信，10× 的对比也会变成自我安慰。
- 判定规则：采样窗口内，主进程的全部后代（`ParentProcessId` 递归）+ `-IncludeNames` 命中的同机
  进程都计入。`-IncludeNames` 支持精确名与通配（`-ilike`），例如 `postgres*`。
- `Measure-Desktop.ps1` 输出的 `process_names` 记录了每次采样看到的镜像名，`samples[]` 里有每
  个采样点的明细，写报告时把 `process_names` 贴到对照报告的脚注，方便复核树里到底有什么。
- 为了不在机器上留下孤儿进程，采样结束后脚本按 `CloseMainWindow()` → 10s 等待 → `Stop-Process`
  的次序收尾；`-StopTreeOnExit` 会额外清理采样期间见过的、命中 `-IncludeNames` 的残留进程
  （默认关闭，避免误杀你自己另外开着的 Postgres/Redis）。

### 4.4 GPU 显存不计入 RSS

`WorkingSetSize`（任务管理器的「工作集 / 内存」）不包含 GPU 驱动显存与 Chromium 的显存/共享内
存开销。PRD §4.5 明确「GPU 驱动显存不计入 RSS 目标」，所以：

- 报表里的 `rss_mb_*` 一律是 `Win32_Process.WorkingSetSize` 之和，**不是**「专用 GPU 内存 + 共享
  GPU 内存 + 工作集」的总和。
- 这会让旧版 Electron 的基线偏保守（对旧版有利），新版也会同样偏保守；两边口径一致才可比。
- 报告里要写清用了哪种口径（任务管理器 / `Get-Counter '\Process(*)\Working Set'` / CIM
  `Win32_Process.WorkingSetSize`）。本脚本用的是第三种，即 CIM，和任务管理器的「内存」列
  是同一个计数器来源。

### 4.5 旧版网关基线

```powershell
python scripts/perf/bench_http.py --label old `
    --base-url http://127.0.0.1:8000 --path /v1/healthz `
    --duration 20 --concurrency 64 --warmup 3 `
    --output reports/perf-old-gateway.json
```

（旧 Go 网关的默认监听端口/前缀按实际部署填；若旧版是 `http://127.0.0.1:8000/healthz`，
去掉 `/v1` 即可。并发/时长必须与新版那一轮**完全一致**，否则不构成对比。）

---

## 5. 新版采集命令示例

```powershell
# 桌面端（release 构建）
pwsh -File scripts/perf/Measure-Desktop.ps1 `
    -ExePath 'rust\target\release\chiron-desktop.exe' `
    -Label new -AppVersion '2.0.0' `
    -SampleSeconds 10 -WarmStart `
    -OutputJson reports/perf-new-desktop.json

# 网关（首选 Python 版）
python scripts/perf/bench_http.py --label new `
    --base-url http://127.0.0.1:8000 --path /v1/healthz `
    --duration 20 --concurrency 64 --warmup 3 `
    --output reports/perf-new-gateway.json

# 网关（只有 PowerShell 的采集机）
powershell -ExecutionPolicy Bypass -File scripts\perf\Measure-Gateway.ps1 `
    -BaseUrl http://127.0.0.1:8000 -Path /v1/healthz -Label new `
    -DurationSeconds 20 -Concurrency 64 -WarmupSeconds 3 `
    -OutputJson reports/perf-new-gateway.json
```

新版桌面单进程时不需要 `-IncludeNames`（进程树里只剩 `chiron-desktop.exe`；若起了 WebView 弹窗
子进程，把它列进去并在报告里注明）。

---

## 6. 分位数公式（两边必须一致）

nearest-rank：对已升序的 `n` 个样本，

```
idx = ceil(p / 100 * n) - 1      # 再夹到 [0, n-1]
p-th = sorted[idx]
```

`bench_http.py` 里是 `percentile_of_sorted`，`Measure-Gateway.ps1` 里是 `Get-PercentileOfSorted`，
两处实现相同。延迟 = 客户端单次请求往返（含读完响应体），单位毫秒，保留 3 位小数。前
`--warmup` / `-WarmupSeconds` 秒的请求**计入** success/error/rps，但**不计入**延迟样本；
`rps = success_count / elapsed_seconds`，其中 `elapsed_seconds` 是实测墙钟长度（含 warmup，
所以开了 warmup 时 rps 偏保守），`notes` 里会写明。

---

## 7. 结果如何归档

1. 采集脚本产出的是**单脚本原始结果**：`reports/perf-old-desktop.json`、
   `reports/perf-new-gateway.json` 之类。
2. 汇总时复制 `reports/perf-baseline-template.json` 成 `reports/perf-<label>-<date>.json`
   （`<label>` ∈ `old` / `new`，`<date>` = `YYYYMMDD`，例 `reports/perf-old-20260105.json`），
   把原始结果里的数字抄进 `metrics.*.value`，`measured` 置 `true`，在 `notes` 里写
   工具名 + 原始结果文件名 + 关键参数（并发/时长/采样秒数）。
3. 没测的指标保持 `value: null`、`measured: false`，**禁止用别的环境的数字或估算值填充**。
4. `reports/perf-<version>-<date>.json`（PRD §4.4 的命名）用于**每次发布**的端到端报告，
   `metadata.app_version` 必填；旧版/新版对照报告用 `reports/perf-baseline.md`
   （按 `reports/perf-baseline-template.md` 填）。
5. 每个里程碑出口附一份性能报告（PRD §4.4），M7 出终版「旧版 vs Rust 版」对照。

---

## 8. 输出字段说明

### 8.1 `Measure-Desktop.ps1`

参数：

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `-ExePath` | 必填 | 要被测量的可执行文件 |
| `-Arguments` | `''` | 原样透传给 `Start-Process -ArgumentList` |
| `-SampleSeconds` | `10` | RSS 采样总时长，`0` = 只测启动 |
| `-OutputJson` | `reports/perf-desktop.json` | 输出 JSON 路径（父目录自动创建） |
| `-Label` | `new` | `old` / `new` |
| `-IncludeNames` | `@()` | 额外纳入进程树的镜像名（精确名或通配） |
| `-ProcessName` | `''` | 单个附加名，等价于往 `-IncludeNames` 加一项 |
| `-SampleIntervalMs` | `1000` | 采样间隔（≥50） |
| `-StartupTimeoutSeconds` | `120` | 等窗口句柄的超时 |
| `-CloseTimeoutSeconds` | `10` | `CloseMainWindow()` 后的等待，超时改 `Stop-Process` |
| `-PollIntervalMs` | `25` | 窗口句柄轮询间隔 |
| `-WarmStart` | 关 | 关闭后立即再启动一次，填 `warm_start_ms` |
| `-StopTreeOnExit` | 关 | 收尾时清理采样期间见过的、命中 `-IncludeNames` 的残留进程 |
| `-NoClose` | 关 | 不关闭被测进程（自己手动收尾时用；会跳过 warm 启动） |
| `-AppVersion` | `''` | 写进 JSON 的版本号 |
| `-WorkingDirectory` | 可执行文件所在目录 | 工作目录 |
| `-Notes` | `''` | 写进 JSON 的自由备注 |

输出 JSON 主要字段：

| 字段 | 含义 |
| --- | --- |
| `label` / `generated_at` / `host` / `os` / `ps_version` | 环境与身份 |
| `exe_path` / `arguments` / `app_version` | 被测对象 |
| `startup_method` | 恒为 `main_window_handle`（口径下限见 §9） |
| `cold_start_ms` / `cold_start_status` / `cold_start_exit_code` | 冷启动耗时与状态（`ok` / `exited_before_window` / `timeout` / `process_handle_lost`） |
| `warm_start_ms` / `warm_start_status` | 热启动（仅 `-WarmStart`） |
| `rss_mb_median` / `rss_mb_max` | 进程树 RSS 之和的中位数 / 最大值 |
| `process_count_peak` | 进程树节点数峰值 |
| `process_names` | 采样期间见过的镜像名（去重排序） |
| `include_names` | 本次 `-IncludeNames`/`-ProcessName` 的生效值 |
| `shutdown_mode` | `close_main_window` / `stop_process` / `already_exited` / `no_close` / `no_process` |
| `sample_count` / `samples[]` | 采样点数与明细（`t_ms`、`rss_mb`、`process_count`、`process_names`） |
| `limitations[]` | 该次测量固有局限（与 §9 一致） |

退出码：`0` 正常；`1` 冷启动状态不是 `ok`（JSON 仍会写，`cold_start_status` 说明原因）；`2` 参数/环境错误。

### 8.2 `Measure-Gateway.ps1` / `bench_http.py`

| PS 参数 | Python 参数 | 默认 | 说明 |
| --- | --- | --- | --- |
| `-BaseUrl` | `--base-url` | `http://127.0.0.1:8000` | 网关根地址 |
| `-Path` | `--path` | `/healthz` | 请求路径 |
| `-Method` | `--method` | `GET` | `GET` / `HEAD` / `POST` |
| `-DurationSeconds` | `--duration` | `10`（PS）/ `10.0`（Py） | 压测时长（不含 warmup） |
| `-WarmupSeconds` | `--warmup` | `0` | 预热秒数 |
| `-Concurrency` | `--concurrency` | `32` | 并发数（PS 上限 128） |
| `-TimeoutSeconds` | `--timeout` | `5` | 单请求超时 |
| `-MaxErrorRate` | `--max-error-rate` | `0.01` | 错误率上限，超过则退出码 `1` |
| `-OutputJson` | `--output` | `reports/perf-gateway.json` | 输出路径 |
| `-Label` | `--label` | `new` | `old` / `new` |
| `-Notes` | — | `''` | 备注 |

输出 JSON 字段（两者同名同义）：`tool`、`implementation`（`python-stdlib` /
`powershell-runspace`）、`schema_version`、`label`、`generated_at`、`host`、`os`、
`base_url`、`path`、`method`、`target_url`、`concurrency`、`duration_seconds`、
`warmup_seconds`、`timeout_seconds`、`elapsed_seconds`、`requests_total`、`success_count`、
`error_count`、`error_rate`、`rps`、`latency_ms{samples,p50,p95,p99,max,mean}`、`notes`；
PS 版另有 `ps_version`、`user`、`worker_errors`、`limitations[]`，Python 版另有
`python_version`。类型上有个小差异：`notes` 在 Python 版是**字符串数组**（内置的口径说明），
在 PS 版是 `-Notes` 传入的**字符串**；汇总时两者都不要丢。

退出码（两者一致）：`0` 正常；`1` 错误率超过阈值；`2` 参数错误或一个成功请求都没有（网关没起来）。

---

## 9. 已知局限（写报告时必须照抄进脚注）

1. **`MainWindowHandle` 轮询只代表「窗口句柄出现」，不代表首帧可交互。**
   `Process.MainWindowHandle` 在 Windows 报告了主窗口后才非零，它给的是冷启动的**下界到中界**
   之间的一个点，且 `WM_PAINT` 首帧并未发生。PRD §4.2 的口径是「到主窗口首帧可交互」，
   因此 `cold_start_ms` 要与应用内埋点（旧版 Electron 日志打点、新版 `tracing` 打点）交叉验证；
   只报本脚本的数字时，必须在报告里把 `startup_method = "main_window_handle"` 一起写出。
2. **轮询精度 = `-PollIntervalMs`（默认 25ms）+ 一次 `Process.Refresh()` 的开销。**
   对 ≤1.5s 的目标（以及旧版秒级启动）这个误差可接受；不要用它去分辨 10ms 级差异。
3. **CIM 采样是快照，不是瞬时同步。** `Get-CimInstance Win32_Process` 一次快照，PID 复用理论上
   会把无关进程挂进树里；这也是为什么每个采样点在**同一份快照**内完成递归，不做跨快照差值。
   采样间隔（默认 1s）内出现的短命子进程可能被漏掉，`process_count_peak` 因此是下界。
4. **`WorkingSetSize` 不含 GPU/驱动显存**（PRD §4.5）。任务管理器的「内存」列是同一计数器，
   两边可比；任务管理器的「专用 GPU 内存」不计入。
5. **`CommandLine` 在非提权时对其他用户的进程可能为空**（脚本已只读取不落盘敏感信息，报告里
   不要贴完整命令行）。
6. **PowerShell 版本差异**：`Measure-Gateway.ps1` 不用 `ForEach-Object -Parallel`（7 专属），
   用 RunspacePool + `HttpClient`；`Measure-Desktop.ps1` 只用 5.1 就有的 CIM cmdlet。两个脚本
   都按 5.1 语法写，7+ 也能跑。PS 版压测受 PowerShell 管线开销限制，单个 worker 大约在几千
   RPS 量级；目标 ≥50k RPS 时**必须**用 `bench_http.py` 或 `oha`/`wrk` 交叉验证。
7. **Python 版压测端本身也会消耗 CPU**：`perf_counter` 与响应读取之间的线程调度抖动会抬高
   P99，极高吞吐下客户端先成为瓶颈。报告里要写清压测工具与并发。
8. **热启动口径**：`-WarmStart` 是「关掉再冷起一次」，不含单实例 hand-off 唤起（新版可能走
   已有进程唤起窗口，这部分需要另行测量，否则会把「唤起」误记为「没起来」）。
9. **上游延迟不纳入 10×（PRD §4.5）**：LLM 生成、外部 API、用户网络的耗时单列；本文档所有
   本地指标都不含上游网络时间。端到端指标要拆「本地开销」与「上游耗时」两列。
10. **未在本批脚本覆盖**：空闲 CPU、安装/升级耗时、UI 帧相关的页面切换/滚动/流式帧、扇出、
    SSE 并发、工具调度、存储 P99。它们由 `chiron-bench`（criterion 微基准）与 UI 驱动/手工
    计时覆盖，字段在模板 JSON 里已就位，采集方式见 §3 的「自动化」列。
11. **首次运行偏差**：新版首次建库/导入旧数据会慢于稳态；稳态指标在第二次及以后的运行上取。
