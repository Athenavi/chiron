# gpui_platform_web 0.3.0 输入镜像 diff 修复与真实浏览器回归

- 日期：2026-12-30（Asia/Shanghai）；浏览器运行时段 UTC `2026-12-30T00:15:38Z–00:16:08Z`。
- 基线：分支 `gpui-kit`，HEAD `c8368318f4e108f2d8d552e28ecd689a09c0ba916bff49ea579fcd8555bd3be7`（`feat(app): verify browser tool approvals and fix edited history replay`）。开始时 `git status --short --branch` 只有分支行，工作区干净。
- 本任务允许范围：`rust/vendor/gpui_platform_web/**`、根 `rust/Cargo.toml` 的 `[patch.crates-io]`、`THIRD_PARTY_NOTICES.md`、仅在必要时改 `rust/crates/chiron-web/**` / `rust/crates/chiron-ui/**`，以及 `reports/browser-e2e-input-fix-*`。实际只改了 vendor、根 `rust/Cargo.toml`、由其派生的 `rust/Cargo.lock`（仅移除被 patch 包的 registry 来源/校验和两行）和 `THIRD_PARTY_NOTICES.md`；`chiron-web` / `chiron-ui` 源码无需修改。未改 engine/gateway/store/client/desktop/cli、docs、`.gitignore`；未 git commit/checkout/stash。
- 并发说明：验证期间另一个 agent 在改 `rust/crates/chiron-gateway`（包括 `auth.rs`、`config.rs`、`router.rs`、`sqlite.rs`、`lib.rs`、测试及新增 `login_rate_limit.rs`）。这些不在本任务范围，也未被本任务触碰。本轮 `cargo build -p chiron-cli` 与 `cargo test -p chiron-cli` 均一次成功，未遇到 gateway 中间态编译错误；浏览器 E2E 用的 debug CLI 由当时工作区构建，之后 gateway 仍有并行修改。
- **结论：修复与真实浏览器回归通过。** Chrome 153.0.8010.53 与 Edge 159.0.4402.78 在 release wasm（补丁后构建）+ 真实 `chiron-cli serve` + 本地 OpenAI-compatible stub 下，均在真实 Textarea 中完成 **Edit → Ctrl+A → 一次 `Input.insertText` 整段替换为 78 字符共享前缀 JSON → 应用编辑**；两浏览器各自全部 28 项检查通过：`POST /approvals` HTTP 200、审批请求体就是替换 JSON、工作区 `edit.txt` 内容/字节数正确、回合 `completed`、token 300/80。未再出现「参数不是合法的 JSON」。

## 1. Vendored 版本、来源与 patch 配置

- 来源：本地 cargo registry `D:\scoop\persist\rustup-msvc\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\gpui_platform_web-0.3.0`，原样复制到 `rust/vendor/gpui_platform_web/`（含 `.cargo-ok`、registry 归一化后的 `Cargo.toml`、`Cargo.toml.orig`、`Cargo.lock`、`LICENSE-APACHE` 与全部 `src/`）。
- 包名/版本（以 crate `Cargo.toml` 为准）：`gpui_platform_web 0.3.0`，Apache-2.0。crates.io 校验和 `2d7d976cfb355527f06b3b5733649b0f0403dbf4187b8fb4c28bd2ce835cf5fa`；发布包记录的 VCS commit `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`（`crates/gpui_platform_web`，上游 `zed-industries/gpui`）。
- 根 `rust/Cargo.toml` 仅新增：

```toml
[patch.crates-io]
gpui_platform_web = { path = "vendor/gpui_platform_web" }
```

- `cargo tree -p chiron-web --target wasm32-unknown-unknown -i gpui_platform_web` 实际输出 `gpui_platform_web v0.3.0 (D:\desket\compare\chiron\rust\vendor\gpui_platform_web)`，链为 `chiron-web → chiron-ui/gpui-kit → gpui_platform_web`（以及 `gpui-kit → gpui_platform → gpui_platform_web`），确认构建用的是本地补丁而不是 registry 源码。
- `rust/Cargo.lock` 的变化仅为该包的两行：删除 `source = "registry+..."` 与 `checksum = "..."`；没有任何依赖版本、feature 或其它包的变化。
- vendor 内新增 `LICENSE`（与上游 `LICENSE-APACHE` 逐字节相同，供按 `LICENSE` 查找的工具使用）、`PATCHES.md`（上游来源/commit/校验和、许可证、全部本地改动与维护说明）。`THIRD_PARTY_NOTICES.md` 的 Rust GPUI 表新增 `gpui_platform_web` 0.3.0 vendored patch 行，注明 Apache-2.0、crates.io 来源与本地 `PATCHES.md`。
- 相对 registry 原始 crate 的完整差异（脚本比较全部文件后确认）：
  - 修改 `Cargo.toml`：末尾加空 `[workspace]` 表，使这份 vendor 不并入 Chiron 的 `rust/` workspace，可独立用 manifest 跑测试；registry 归一化 manifest 已展开所有 workspace 继承字段，无需其它改动。
  - 修改 `src/events.rs`：`register_input` 改用纯函数 `diff_input`，并更新注释。
  - 修改 `src/gpui_platform_web.rs`：声明 `input_diff`（wasm 或 test）；把 `glyph_cache`、`run_replacements` 的编译条件从 `any(wasm, test)` 收紧为 `wasm`（原因见 §3.1）。
  - 新增 `src/input_diff.rs`（算法 + 测试）、`PATCHES.md`、`LICENSE`。
  - 其余文件（含 `LICENSE-APACHE`、`Cargo.toml.orig`、`Cargo.lock`、`.cargo-ok`）与 registry 逐字节一致。

## 2. 根因与修复算法

### 2.1 原缺陷

`gpui_platform_web 0.3.0` 的 `src/events.rs::register_input` 对隐藏 textarea 的 `old_value/new_value` 做全值公共前缀/后缀 diff：

- 它先按 IME 的 post-edit caret 锚定 suffix（全选替换后 caret 在新文本末尾，故 anchored suffix = 0），否则回退到全值公共后缀；
- 然后**不参考** `ime_mirror.stored_selection()` 算公共前缀，`inserted_text = new[prefix..len-suffix]`；
- stored selection 只在之后再用于换算 `removed_before_selection/removed_after_selection`（供 GPUI `replace_text_in_range` 选区映射）。

原失败的 77→78 字符 JSON 替换中，新旧文本公共前缀是 30 个 UTF-16 单元的 `{"path":"edit.txt","content":"`。旧算法得到 `prefix=30`、anchored `suffix=0`，于是 `inserted_text` 只有 `EDITED_BY_BROWSER_TEXTAREA_2026-12-30 | 编辑后的内容"}`（48 单元），GPUI 草稿丢了 30 单元前缀；应用编辑时提示「参数不是合法的 JSON」，且没有发出 `POST /approvals`。修复前证据沿用旧报告：`reports/browser-e2e-tools-smoke.md` §7.1 与下列截图（本轮未回退源码重造）：

![修复前：应用编辑提示参数不是合法的 JSON](browser-e2e-tools-edit-json-error.png)

### 2.2 新算法（`src/input_diff.rs::diff_input`）

纯函数，无 `web_sys`/wasm 依赖，输入为 old/new 字符串、stored selection `(s, e)`（UTF-16 单元）与 post-edit caret，返回 `removed_before_selection`、`removed_after_selection`、`inserted_text`：

```text
old_units/new_units = encode_utf16(old/new)
s, e = clamp(stored_selection 到 old_units.len(), 且 e >= s)
max_prefix = s
max_suffix = old_len - e

suffix = min(
    anchored_suffix(若 new_len - caret <= old_len 且 old 尾 == new 尾),
    max_suffix
)  // 否则用全值公共后缀再取 min
prefix = min(
    common_prefix(old_units, new_units),
    max_prefix,
    old_len - suffix,
    new_len - suffix
)

removed_before_selection = s - prefix
removed_after_selection  = (old_len - suffix) - e
inserted_text            = String::from_utf16_lossy(new_units[prefix .. new_len - suffix])
```

- **选区位界限定**：浏览器在 `input` 事件里替换的就是 mirror 的 stored selection，因此公共前缀不得越过 `s`（不能把选区左侧的旧文本算进“替换范围”），公共后缀不得越过 `old_len - e`（不能吞掉选区右侧）。这正是修复点：全选 `s=0, e=77` 时 `max_prefix=0, max_suffix=0`，得到 `prefix=0, suffix=0`，`inserted_text` 为完整 78 单元新 JSON，`removed_before/after=0`。
- **保留原有 IME caret 锚定与非 IME 回退**：suffix 仍优先取“post-edit caret 之后全部文本”（若其与 old 尾部一致），否则取全值公共后缀；只是最后都被 stored selection 的右侧余量截断。`src/events.rs` 仍在同一同步回调里查询 `selected_text_range(false)`，用 `selection.range.start - removed_before .. selection.range.end + removed_after` 调用 `replace_text_in_range`，不使用 mirror 的文档绝对坐标。
- **多字节 UTF-16 语义**：所有长度、选区、caret 和删除量都以 UTF-16 code unit 计，与 DOM selectionStart/End 及 GPUI input-handler 协议一致。另加 surrogate pair 保护：若 prefix 边界落在高/低代理之间、或 suffix 起点落在低代理上，就把边界向外移动（prefix-- / suffix--），并用 `from_utf16_lossy` 保留兜底；测试确认不会出现 U+FFFD 或半个 emoji。
- **正确性要点**：对浏览器确实只替换 `[s,e)` 的编辑，`new = old[..s] + I + old[e..]`。此时公共前缀至少为 `s`（被 `max_prefix=s` 截为 `s`），caret 在 IME/insertText 插入内容末尾时 anchored suffix = `old_len - e`（被 `max_suffix` 截为 `old_len-e`）；于是 `inserted_text = I`、两个删除量都是 0。整段替换、部分选区替换、折叠选区纯插入、选区删除、以及替换选区的中文/emoji 文本都满足这一形式；Backspace/Forward Delete（折叠选区、删除点在选区左侧/右侧）由 caret 锚定或公共后缀与选区边界算出正确的 `removed_before/after`；非选区编辑（如 autocorrect 越过选区）则由 caret 锚定 + 可选公共前后缀得到能重建 `new` 的编辑形状，并由选区边界限制外溢。
- IME 组合输入本身仍走既有 `compositionstart/update/end` 路径（`register_input` 在 `is_composing || event.isComposing` 时早退，`compositionend` 用 `replace_and_mark_text_in_range(None, data)` 提交并 `adopt_element_state`），本次没有改动该路径；`input_diff` 测试包含“用 CJK+emoji 替换被选中的 `ab`”的 IME 提交形状，确保 `removed_*` 与 `inserted_text` 对该形状正确。

## 3. 测试与静态校验

### 3.1 vendor crate 原生测试（含新增 diff 单元测试）

```powershell
cargo fmt --manifest-path rust/vendor/gpui_platform_web/Cargo.toml -- --check
cargo test --manifest-path rust/vendor/gpui_platform_web/Cargo.toml --target-dir rust/target
```

- 均退出码 0；`cargo test` **22 passed；0 failed** = 新增 `input_diff` **15** 项 + 既有 `canvas_fallback` **7** 项（doctest 0）。
- 新增 15 项（`src/input_diff.rs`）：`full_json_selection_replacement_keeps_the_shared_prefix`、`partial_selection_replacement_ignores_shared_inserted_prefix`、`fallback_suffix_is_capped_at_the_selection_end`、`collapsed_insertion_replaces_only_the_inserted_text`、`backspace_removes_units_before_the_caret`、`backspace_removes_a_whole_surrogate_pair`、`forward_delete_removes_units_after_the_caret`、`deleting_the_selection_keeps_the_surrounding_text`、`replacement_counts_utf16_units_for_emoji_and_chinese`、`chinese_partial_selection_keeps_the_shared_prefix`、`ime_commit_shape_with_cjk_and_emoji`、`caret_anchored_suffix_is_preferred_when_it_verifies`、`without_a_caret_the_common_suffix_is_used`、`suffix_boundary_does_not_split_a_surrogate_pair`、`prefix_boundary_does_not_split_a_surrogate_pair`。
- 覆盖：原 77→78 JSON 全选整段替换；部分选区替换（新文本把选区前缀延长、公共前缀越过选区）；无 caret 时回退公共后缀且不得越过选区右界；折叠选区纯插入；Backspace/Delete 的 removed_before/after；删除选区；中文替换共享前缀；emoji（代理对 2 单元）替换/删除；IME 形状提交；caret 锚定 suffix 优先于贪心公共后缀；无 caret 用公共后缀；前后缀边界不劈开代理对。
- **上游原生测试限制**：crates.io 的归一化 `Cargo.toml` 丢掉了上游只在本地 path 存在的 `gpui`/`gpui_util` dev-dependencies；`glyph_cache.rs`、`run_replacements.rs` 里的原生测试因此无法在发布包上编译（`use gpui_util`/`use gpui` unresolved）。为让本 crate 的原生测试可用，vendor 把这两个模块收紧为仅 wasm 编译（已在 `PATCHES.md` 说明），没有改它们的源码；`canvas_fallback` 测试仍可原生运行。wasm 行为由真实浏览器回归覆盖。

### 3.2 Chiron 工作区命令（真实结果）

均在本轮 vendor 代码定稿后执行；native 命令在 `rust/` 下，wasm check/clippy 在 `rust/` 下。

| 命令 | 结果 |
| --- | --- |
| `cargo check -p chiron-web --target wasm32-unknown-unknown` | 退出码 0；约 4.02s（热缓存）；cargo 输出 `Checking gpui_platform_web v0.3.0 (...vendor...)` |
| `cargo test -p chiron-web` | **10 passed；0 failed**；doc tests 0 |
| `cargo clippy -p chiron-web --all-targets -- -D warnings` | 退出码 0，无 warning |
| `cargo clippy -p chiron-web --target wasm32-unknown-unknown --all-targets -- -D warnings` | 退出码 0，无 warning |
| `cargo test -p chiron-ui` | **136 passed；0 failed**；doc tests 0 |
| `cargo test -p chiron-engine` | **113 passed；0 failed**（lib 14 + contract_validation 37 + openai_provider 15 + runtime 14 + sse_client 13 + sse_parser 20）+ **1 doctest passed** |
| `cargo test -p chiron-engine workspace::` | **14 passed**；其余 99 项按过滤未跑 |
| `cargo test -p chiron-cli` | **41 passed；0 failed**（lib 23 + tests/cli.rs 6 + tests/serve.rs 12）；doc tests 0 |
| `cargo build -p chiron-cli` | 退出码 0；约 7.84s；`chiron-cli.exe --version` → `chiron-cli 0.1.0` |
| `cargo tree -p chiron-web --target wasm32-unknown-unknown -i gpui_platform_web` | 显示 `gpui_platform_web v0.3.0 (D:\desket\compare\chiron\rust\vendor\gpui_platform_web)` |
| `powershell -NoProfile -ExecutionPolicy Bypass -File rust/crates/chiron-web/scripts/build-wasm.ps1 -BuildProfile release` | 退出码 0；墙钟 14.39s，cargo `Finished release profile ... in 10.99s`；wasm-bindgen 0.2.130 与页面复制完成 |

- 额外检查（非任务硬性要求）：`cargo clippy --manifest-path vendor/gpui_platform_web/Cargo.toml --target-dir target --all-targets -- -D warnings`（native）退出码 0；`--target wasm32-unknown-unknown --no-default-features` 退出码 101，仅因上游既有 `redundant_clone` lint（`src/dispatcher.rs:173`、`src/platform.rs:179`）在当前 clippy 1.100 下报错；本次新增代码无该告警。`chiron-web` 的 required wasm clippy（依赖不作为 primary lint）通过。未改这些上游代码以保持补丁最小、与任务根因无关。
- 未运行全 workspace `cargo test` / `cargo clippy --workspace` / `cargo fmt --all`（gateway 正被并行修改、范围外）。
- release dist（`rust/crates/chiron-web/dist/`，保持被 `.gitignore:201` 忽略、未入库）：

| 文件 | 字节 | SHA-256 |
| --- | ---: | --- |
| `chiron_web_bg.wasm` | 25,301,203 | `0cd9881f7c7927d43cf36746215a588c3166993e55b9830863b7af5659892a61` |
| `chiron_web.js` | 176,091 | `88f07e32ced6aa50c3423970fa1ee7d5969e6f96217c229e255f0386365c436a` |
| `index.html` | 3,988 | `eb72efda4a15c7eee3d585c1b61d65d7f42b27e843a1cd1690e0994537a757c8` |

- 旧 release wasm 为 25,302,047 字节；本轮重建后 25,301,203 字节（-844 B），并含补丁源码。

## 4. 真实浏览器回归

### 4.1 环境与方法

- 使用旧报告 §3/§4 的方法，但驱动脚本为本轮临时重写（Node v25.2.1，无 npm 依赖，原始 WebSocket CDP；未入库，收尾删除）：
  - release `dist` 由上述 `build-wasm.ps1 -BuildProfile release` 重新生成；debug `chiron-cli.exe` 同上。
  - 每个浏览器独立临时目录（data / workspace / profile / logs），独立本地 OpenAI-compatible stub（`ThreadingHTTPServer` 等价的 Node `http` server，仅绑定 `127.0.0.1:0`；`GET /healthz` 与 `POST /v1/chat/completions` SSE）。stub 记录请求体、鉴权**是否存在且方案为 Bearer**（不记录值），不访问外网。
  - CLI 启动参数：`serve --data-dir <temp>/data --bind 127.0.0.1:0 --web-dir D:\desket\compare\chiron\rust\crates\chiron-web\dist --workspace <temp>/workspace`；环境仅通过 `CHIRON_OPENAI_API_KEY`（本地 stub dummy key）、`CHIRON_OPENAI_MODEL=chiron-input-fix-e2e-model`、`CHIRON_OPENAI_BASE_URL=http://127.0.0.1:<stub-port>/v1` 注入。启动日志确认监听回环与静态资源同源；Chrome origin `http://127.0.0.1:33323`，Edge origin `http://127.0.0.1:52604`。
  - 浏览器：Chrome `153.0.8010.53` 与 Edge `159.0.4402.78`，`--headless --remote-debugging-port=0`、独立 `--user-data-dir`、`--window-size=1440,900`、DPR 1、禁扩展/后台网络/翻译/代理；启动环境过滤全部 `CHIRON_*`。CDP `Emulation.setDeviceMetricsOverride` 固定 1418×802、DPR 1（证据 `meta.viewport` 与 `snapshots.page` 确认）。
  - 真实输入：`Input.dispatchMouseEvent`（mouseMoved/Pressed/Released）点击 canvas UI；`Input.insertText` 注入文本；`Input.dispatchKeyEvent`（rawKeyDown/keyUp）发送 Enter 与 Ctrl+A。页面只读 hook 记录 `beforeinput`/`input`/`keydown` 与 error/unhandledrejection；不修改 UI 状态。
  - 只读网络观测：`Network.requestWillBeSent`（含 POST body）、`responseReceived`、`loadingFinished/Failed`、`requestWillBeSentExtraInfo`（仅记录 Authorization 头**是否存在**，不保存值）。
- 场景（每浏览器一个全新会话，共 2 个会话）：
  1. 打开 `origin/` → 等待 canvas 与 `GET /v1/sessions` 200 → 点击侧栏「对话」(78,108) → 点击「新会话」(489,140)。
  2. 点击 composer (780,666) → `Input.insertText` 用户消息 `EDIT_CASE 请在浏览器里编辑 write_file 参数后提交审批` → Enter 发送。
  3. stub 首轮 SSE 发 `write_file` 工具调用（`call_input_fix_edit_1`，arguments 为 77 字符 `{"path":"edit.txt","content":"ORIGINAL_CONTENT_FROM_STUB_SHOULD_BE_REPLACED"}`）；页面进入「等待审批」。
  4. 点击工具卡「编辑」(714,431) → 真实 Textarea 自动聚焦，隐藏 textarea 值 = 77 字符原始 JSON。
  5. 发送 Ctrl+A（隐藏 textarea 选区变为 0..77）→ **仅一次** `Input.insertText` 整段替换为 78 字符 `{"path":"edit.txt","content":"EDITED_BY_BROWSER_TEXTAREA_2026-12-30 | 编辑后的内容"}`（与旧 JSON 公共前缀 30 单元）。
  6. 点击「应用编辑」(613,544) → 等待审批请求、工具结果、最终回复与 turn 完成。
- 修复前证据沿用 `reports/browser-e2e-tools-smoke.md` §7.1 + `browser-e2e-tools-edit-json-error.png`（见 §2.1）；本轮没有回退旧源码重新制造失败。

### 4.2 浏览器结果

| 项目 | Chrome 153.0.8010.53 | Edge 159.0.4402.78 |
| --- | --- | --- |
| 页面/视口 | `Chiron Web`，1 canvas + 1 hidden textarea，1418×802、DPR 1 | 同左 |
| 编辑打开时 textarea | focused，`valueLength=77`，值 = 原始 JSON | 同左（逐字符相同） |
| Ctrl+A 后 | `selectionStart=0, selectionEnd=77`，值仍为原始 JSON | 同左 |
| 单次 `Input.insertText` | `beforeinput`：`dataChars=78`，替换前 `valueLength=77`、选区 0..77；`input`：`valueLength=78`、`selectionStart=selectionEnd=78` | 同左 |
| 已输入后 canvas GPUI 草稿（目视） | 完整显示 78 字符 JSON（含 `{"path":"edit.txt","content":"` 前缀） | 同左 |
| `POST /approvals/...` | **HTTP 200**，`POST /v1/sessions/sess_61da2e4ec8321fa4a3c30b350d7be4ec/approvals/call_input_fix_edit_1` | **HTTP 200**，`POST /v1/sessions/sess_c043b14c0fcdbdc9672070cb3efb8551/approvals/call_input_fix_edit_1` |
| 审批请求体 | `decision:"edit"`，`arguments` 与替换 JSON 完全一致（完整 body 见证据 JSON `approval.postData`） | 同左 |
| 工作区 `edit.txt` | 内容与替换 JSON 的 `content` 完全相同（46 字符，**58 UTF-8 字节**；见证据 JSON `workspace`） | 同左 |
| 回合响应 | HTTP 200，`status:"completed"`，`input_tokens:300`，`output_tokens:80`，3 条消息 `assistant(tool_call)/tool/assistant` | 同左 |
| 最终助手文本 | `工具已完成：write_file 已写入 edit.txt（58 字节）。INPUT_FIX_FINAL_END_MARKER_2026-12-30` | 同左 |
| 证据 JSON 检查 | **28/28 为 true，overallPassed=true** | **28/28 为 true，overallPassed=true** |
| 清理 | browserExit `{code:0}`、browserClosedByUs、cliExit SIGTERM、stubClosed、runRootExistsAfterCleanup=false | 同左 |

- 两份证据中的输入 hook 都只有 4 个事件：用户消息输入的 `beforeinput`(37)+`input`(37)，以及替换时的 `beforeinput`(78)（valueLength 77、选区 0..77）+`input`(78)（valueLength 78、光标 78..78）。即替换是**一次** `insertText`，不存在先 Backspace 再逐字符输入。
- 审批/事件请求在网络层的收尾为 `status=200`、`canceled=true`、`net::ERR_ABORTED`：这与旧报告 §7.2 相同（wasm 客户端 `post_json_ignoring_response` 在 2xx 后不读 body；`/v1/events` 在回合结束后由 UI 主动关闭），不是失败。证据 JSON 的 `approval.responseFailedAsExpectedBodyDiscard=true`；除这些预期 aborts 外无其它 loadingFailed。
- 两浏览器均无 HTTP 4xx/5xx、无 `console.error`、无未捕获异常、无 window `error`/`unhandledrejection`；console 为 9 条 info/warning（WebGPU/字体等已知项），`Log.entryAdded` 仅 1 条已知 `powerPreference` warning（见证据 JSON）。
- 第二轮上游请求（stub 记录）messages 角色为 `user, assistant, tool`，tool 内容 `{"bytes":58,"path":"edit.txt","replaced":false}`，tool_call_id 与首轮 id 一致。附加观察：在 HEAD `c836831` 下，回放的 assistant tool_calls arguments 已是**编辑后**参数（key 顺序为 `content,path`），与 `tool` 结果/工作区一致；旧报告 §7.3 的「回放仍是原始参数」已不再复现。
- 清理：两个正式 run 的浏览器均经 CDP `Browser.close` 正常退出（exit code 0），CLI 由驱动 SIGTERM，stub server 关闭；临时 data/workspace/profile/logs 整个 run 目录收尾删除（`runRootExistsAfterCleanup=false`）。探索运行的临时目录与本地 driver/stub/日志也在收尾手工删除。`dist/` 保持 ignored。

### 4.3 截图

修复后 Chrome（一次 insertText 后，canvas Textarea 完整合法 JSON）：

![Chrome 一次 insertText 后完整 JSON](browser-e2e-input-fix-chrome-typed.png)

Chrome 最终（工具结果 58 字节、Token 用量 300/80、最终回复）：

![Chrome 最终状态](browser-e2e-input-fix-chrome-final.png)

Edge（同理）：

![Edge 一次 insertText 后完整 JSON](browser-e2e-input-fix-edge-typed.png)

![Edge 最终状态](browser-e2e-input-fix-edge-final.png)

等待审批的截图也已保留：`browser-e2e-input-fix-chrome-await.png`、`browser-e2e-input-fix-edge-await.png`。

## 5. 证据文件

本轮新增均位于 `reports/`，均为未跟踪新增；不含 API key 或网关 token（证据 JSON 的 `noAuthorizationTokensOrKeysInEvidence=true`）。

| 文件 | 字节 | SHA-256 | 说明 |
| --- | ---: | --- | --- |
| `browser-e2e-input-fix.md` | 本报告 | — | 根因、算法、测试、浏览器回归与维护说明 |
| `browser-e2e-input-fix-chrome.json` | 35,238 | `590c389bb41c24862b6fdb4c2b5aba68ab5dc8c003b6d246f60b0a98d925cbbf` | Chrome 完整证据：28 checks、4 个输入 hook 事件、所有请求/状态/body、上游请求、审批、turn 响应、工作区文件、清理 |
| `browser-e2e-input-fix-chrome-await.png` | 68,729 | `9568fd2988883a62a2996bf1f9f7f044f4ce22b088fae29522390b196d8ce63f` | Chrome 等待审批（原始 77 字符 JSON） |
| `browser-e2e-input-fix-chrome-typed.png` | 78,522 | `96e2b7d69fac04d337b078cf8a150789c9e60b7154ecd1a8c434b41a457d97ab` | Chrome Ctrl+A 后一次 insertText：canvas 显示完整 78 字符 JSON |
| `browser-e2e-input-fix-chrome-final.png` | 76,127 | `acb811a45c605fba3b341190223c3b131b4a53409a06d88c6067577badca869` | Chrome 最终：58 字节工具结果、300/80 token 与最终回复 |
| `browser-e2e-input-fix-edge.json` | 35,225 | `186c653d895408c0c5c42740c2a1ee831b21cb596b757005e899330aab2d12e2` | Edge 完整证据（结构同 Chrome） |
| `browser-e2e-input-fix-edge-await.png` | 68,709 | `173ff1d55d16d9752d5714cc408f49f6a480cac68b92ecdd456401e01d5b401f` | Edge 等待审批 |
| `browser-e2e-input-fix-edge-typed.png` | 78,503 | `8f9eb7491505d820e0ecd7c3d76c64c7f03ed3d88c8ad77737c81f0d5acf3f76` | Edge 一次 insertText 后完整 JSON |
| `browser-e2e-input-fix-edge-final.png` | 76,119 | `ed99137a071821ac775735b6b4508f6863604159de9bb6a0e09517400648d0ee` | Edge 最终状态 |

旧证据（未修改、本轮未重生成）：`browser-e2e-tools-smoke.md`、`browser-e2e-tools-smoke.json`、`browser-e2e-tools-edit-json-error.png`（修复前失败截图）。

## 6. 残留风险与上游维护

- **本地补丁会被升级丢弃**：`[patch.crates-io]` 只在 Cargo 解析 `gpui_platform_web 0.3.0` 时生效。以后升级 gpui-kit/gpui 若引入新的 `gpui_platform_web` 版本，必须单独评估并重跑本回归；若上游版本已修复合入，应删除 vendor 与 patch（不要长期双维护）。本次未核实上游是否已有修复（无外网检索/升级），`PATCHES.md` 也明确记录这一点。
- **Cargo.lock 语义**：被 patch 的包不再有 registry source/checksum；`cargo update`/重新 vendor 时需确认指向本地路径，CI 需拉取整个 `rust/vendor/`。依赖版本均未变。
- **上游原生测试不再全覆盖**：因发布包 manifest 缺 path-only dev-deps，vendor 把 `glyph_cache`/`run_replacements` 原生测试模块收紧为 wasm；本项目用新增 diff 原生测试 + 真实浏览器 wasm 回归补足关键路径，但无法在 native 跑上游全部旧测试。单独对 vendor 跑 wasm clippy `-D warnings` 会在上游既有 `redundant_clone` 处失败，与本补丁无关，未顺手修改。
- **浏览器覆盖边界**：只测了 Windows headless Chrome 153 / Edge 159、WebGPU 成功路径，每个浏览器一个「整段替换共享前缀 JSON」场景。部分选区替换、纯插入/删除、IME 风格替换、中文/emoji 由原生单元测试覆盖；没有真实 IME composition、真实粘贴/右键菜单、移动端、Firefox/Safari/WebKit、WebGL2 fallback、RTL、高 DPI/缩放、窄视口验证。构建为热缓存增量 release，非冷构建。stub 的最终回复很快，`submitted` 与最终截图无显著差异（故只保留 `await/typed/final` 证据）。
- **范围与并发**：本轮验证的是 `chiron-web` 依赖替换与真实输入链路；`chiron-cli`/gateway 的并行改动由其它任务负责，本任务只确认当时 CLI 构建、CLI 41 项测试与浏览器链路通过。未运行全 workspace 测试/clippy。
- **建议后续动作**：将同一场景（Ctrl+A 后一次 insertText 共享前缀 JSON）加入正式浏览器 smoke；向上游 gpui 报告并附最小复现与 `PATCHES.md`/本回归；升级依赖时先跑 `reports/browser-e2e-input-fix.md` 的步骤与 `PATCHES.md` 中的 vendor 原生测试。
