"""不变量：**每条起进程的执行路径都必须有审计落点**（或显式登记为"不需要"）。

为什么要有这条机械断言：2026-10-08 的一次对抗性核查发现——`shell_exec` / `run_code` /
`persistent_shell` 都写 `exec_audit.jsonl`，而**后台命令 `tool_job` 与 git 工具完全没有痕迹**，
偏偏后台命令是最难事后观察的一条。这类缺口靠"看代码"发现不了，只能靠**枚举**。

本测试枚举 `app/` 下所有起进程的位置，并要求每一处都能归入下面三类之一：

1. `AUDITED`：该文件自己写审计（exec / hooks / plugin）；
2. `AUDITED_BY_CALLER`：执行点本身不写，但其**唯一调用方**在每次执行前后都写了
   （必须写清是哪个文件）；
3. `EXEMPT`：**不是"agent 执行的命令"**，理由必须写明（例如只跑固定参数的只读命令）。

新增一处起进程的代码而没归类 ⇒ 本测试失败。`KNOWN_UNAUDITED` 里是**已知缺口**
（不是豁免）：它们在路线图里作为待办跟踪，修好后应移入前列。
"""

from __future__ import annotations

import pathlib
import re

APP = pathlib.Path(__file__).resolve().parents[1] / "app"

#: 起进程的写法（子进程 / 异步子进程）
_SPAWN = re.compile(r"create_subprocess_exec|create_subprocess_shell|subprocess\.(Popen|run|check_output|call)")
#: 注释与字符串字面量（三引号优先）——先剥掉再匹配，否则"黑名单里列举这些名字"的文件
#: （如 `tools/code_guard.py` 把 `subprocess.run` 写成字符串）会被误判成起进程。
_STRING_OR_COMMENT = re.compile(
    r'"""(?:.|\n)*?"""'
    r"|'''(?:.|\n)*?'''"
    r'|"(?:[^"\\]|\\.)*"'
    r"|'(?:[^'\\]|\\.)*'"
    r"|#[^\n]*"
)

#: 文件（相对 app/，POSIX 分隔符）→ (归类理由, 该文件里**必须出现**的审计标记)
#: 标记按**原文**匹配：plugin audit 的落点就是一句 `"plugin_audit.jsonl"` 字面量。
AUDITED = {
    "tools/sandbox.py": ("shell_exec：写 exec_audit", "record_execution"),
    "tools/run_code.py": ("run_code：写 exec_audit", "record_execution"),
    "tools/terminal.py": ("persistent_shell：写 exec_audit", "record_execution"),
    "tools/job_runner.py": ("tool_job（后台命令）：每个终态都写 exec_audit（含取消分支）", "record_execution"),
    "tools/git_tools.py": ("git 工具：写 exec_audit（含超时路径）", "record_execution"),
    "api/plugins.py": ("插件安装/测试：调用 record_plugin 写 plugin_audit.jsonl", "record_plugin"),
    "plugins/ipc_extensions.py": (
        "部署级进程外扩展运行时：宿主按部署清单拉起受信扩展进程（非模型输入），"
        "扩展的 workspace.write 经 broker 记录 plugin audit（record_plugin）",
        "record_plugin",
    ),
    "mcp/client.py": (
        "运行时拉起 MCP 插件进程：写 plugin audit（spawn 成功与失败各一条）",
        "record_plugin",
    ),
    "skill/manager.py": (
        "技能安装路径拉起 MCP stdio 进程：写 plugin audit（含 command-not-found 与通用失败）",
        "record_plugin",
    ),
    "tools/video.py": (
        "video_analyze：ffmpeg 抽帧（参数由工具构造、路径经 safe_join），写 exec_audit",
        "record_execution",
    ),
}

AUDITED_BY_CALLER = {
    "hooks/runner.py": (
        "hooks/manager.py 在每次执行后调用 audit.record_hook（含阻断）；"
        "`command` 形态（批次 2b）另写一条 exec_audit（tool=hook_command）"
    ),
}

EXEMPT = {
    "agent/git_checkpoint.py": (
        "检查点机制**自身的底层实现**，不是 agent 执行的命令：唯一的起进程点是 "
        "`_run_git` 的 `subprocess.run`，argv 全部由代码常量拼出（git 子命令 + 工作区根 + "
        "git 自身输出里取到的路径），列表形式调用、不经 shell，子命令没有一处来自模型或用户输入。"
        "检查点是否成功由 `GitError` 与 `checkpoint mark` 记录体现，混进 exec_audit 只会把"
        "「agent 跑过什么命令」这条审计线索淹没在几十条内部 git 里"
    ),
    "isolation/win.py": (
        "隔离机制**自身的前置配置**，不是 agent 执行的命令：4 处 subprocess.run 全是"
        "固定子命令的 icacls（/grant、/remove、/setintegritylevel、/grant:r），"
        "列表形式调用无 shell 解释，子命令由代码常量决定，只有路径来自调用方。"
        "档位变更本身由 isolation audit（record_level_change）记录，不必混进 exec_audit"
    ),
    "isolation/win_token.py": (
        "同 win.py：2 处 subprocess.run 是固定子命令的 icacls（/grant、/remove），"
        "用于给合成 SID 授权与撤销，不是 agent 执行的命令"
    ),
    "isolation/_low_il_launcher.py": (
        "隔离机制**自身的执行入口**，不是独立命令来源：它只执行父进程传进来的 argv，"
        "而父进程（sandbox/terminal/job_runner/git_tools/video）已在启动前完成准入检查"
        "并写 exec_audit。此处再记一笔会与实际执行重复计数"
    ),
    "api/deps.py": (
        "依赖管理（pip / uv）子进程，不是 agent 工具执行：argv 由依赖 API 按包名拼出、"
        "列表形式调用不经 shell，只作用于引擎自己的 venv；结果作为后台任务日志返回给用户。"
        "把它混进 exec_audit 会把「agent 跑过什么命令」与运维操作混成一条线"
    ),
    "shadow/worktree.py": (
        "影子工作区**自身的投影实现**，不是 agent 执行的命令：git 子命令与参数由代码常量"
        "拼出，列表形式调用、不经 shell，且只在创建/删除/apply 基线时运行；影子状态由"
        "meta/manifest 记录，不需要混进 exec_audit 的“agent 跑过什么命令”线索"
    ),
    "shadow/manager.py": (
        "影子工作区**自身的 git 前置读取**，不是 agent 执行的命令：唯一会起进程的是 "
        "`_checkout_overrides` 里的 `subprocess.run`，只跑 `git config --get` 读 "
        "`core.autocrlf` / `core.eol`（argv 全为代码常量、列表调用、不经 shell），目的是让 "
        "影子 sync 复用真实仓库的换行配置。影子创建/apply/删除由 Worktree 侧统一记录，"
        "读一次配置混进 exec_audit 只会淹没「agent 跑过什么命令」这条线索"
    ),
    "tools/lsp/session.py": (
        "LSP 语言服务器进程：可执行文件与参数来自**服务端语言配置**（不是模型/用户输入），"
        "列表形式调用、不经 shell，且已走 `sandboxed_env()` + 隔离档位 + Job Object。"
        "模型只能通过 LSP 协议请求跳转/诊断，无法指定 argv；起停由 LspSessionManager 记录"
    ),
    "tools/ripgrep.py": (
        "grep 工具的可选后端实现（RIPGREP_ENABLED 开启时）：唯一开进程的位置是用随包 rg "
        "做只读搜索——argv 是固定参数（--json/--no-config/--no-ignore/--hidden/--sort path）"
        "加工具入参 pattern 与经 safe_join 的搜索根，列表调用、不经 shell。它是只读搜索的"
        "实现替换（关闭时逐行读文件），不是 agent 执行的命令，不混进 exec_audit"
    ),
    "tools/xerj_autoindex.py": (
        "xerj 会话自动索引：后台线程调用固定 CLI `xerj --disable-feedback autoindex <项目根> "
        "--url ... --prefix chiron-<hash> --quiet`，argv 由代码常量 + 当前项目根派生，"
        "列表调用、不经 shell，只写 xerj 只读检索索引；不是 agent 执行的命令，"
        "不混进 exec_audit（项目根来自 runtime 工具上下文而非模型传入的任意命令）"
    ),
    "plugins/builtin.py": (
        "内置 MCP 插件启动前的一次性准备命令（cua-driver 的 `telemetry disable`）："
        "argv 全部是模块常量（command + prepare_args），列表调用、不经 shell、5s 超时、"
        "失败不阻塞；与 MCP 插件进程本身由 mcp/client.py 的 plugin audit 记录同类，"
        "属于隐私合规前置动作而不是 agent 执行的命令"
    ),
}

#: 已知缺口（**不是豁免**）：目前为空 —— `mcp/client.py` / `skill/manager.py` 已通过
#: `app/plugins/audit.py` 接入 plugin audit。新增缺口请登记于此并在路线图里跟踪。
KNOWN_UNAUDITED: dict[str, str] = {}


def _spawn_sites() -> dict[str, tuple[str, str]]:
    """返回 {相对路径: (原文, 剥掉注释/字符串后的代码)}，只含真的起进程的文件。"""
    sites: dict[str, tuple[str, str]] = {}
    for path in sorted(APP.rglob("*.py")):
        if "__pycache__" in path.parts:
            continue
        raw = path.read_text(encoding="utf-8")
        code = _STRING_OR_COMMENT.sub("", raw)
        if _SPAWN.search(code):
            sites[path.relative_to(APP).as_posix()] = (raw, code)
    return sites


def test_every_spawn_site_is_classified() -> None:
    sites = _spawn_sites()
    classified = set(AUDITED) | set(AUDITED_BY_CALLER) | set(EXEMPT) | set(KNOWN_UNAUDITED)

    unclassified = sorted(set(sites) - classified)
    assert not unclassified, (
        "以下位置会起进程但没有归类 —— 请判断它是否需要审计，"
        "然后加入 AUDITED / AUDITED_BY_CALLER / EXEMPT（写明理由）或 KNOWN_UNAUDITED：\n  "
        + "\n  ".join(unclassified)
    )

    stale = sorted(classified - set(sites))
    assert not stale, f"归类表里有已经不再起进程的条目（请删除）：{stale}"


def test_audited_sites_really_have_an_audit_marker() -> None:
    """`AUDITED` 里的文件必须真的能看到声明的审计调用 —— 防止归错类（把缺口写成"已修"）。"""
    sites = _spawn_sites()
    missing = [
        f"{name}（缺 {marker}）"
        for name, (_reason, marker) in AUDITED.items()
        if marker not in sites[name][0]
    ]
    assert not missing, f"这些文件被标为 AUDITED 但文件里找不到声明的审计调用：{missing}"


def test_known_gaps_are_not_silently_audited_or_exempt() -> None:
    """已知缺口不许同时出现在"已审计/豁免"里 —— 否则两份记录会互相矛盾。"""
    overlap = (set(KNOWN_UNAUDITED) & (set(AUDITED) | set(AUDITED_BY_CALLER) | set(EXEMPT)))
    assert not overlap, f"同一文件同时被标为已知缺口与已处理：{sorted(overlap)}"
