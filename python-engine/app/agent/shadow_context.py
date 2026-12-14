"""影子工作区提示段：让模型知道"你改的不是真实项目"。

## 为什么必须有这一段

影子模式的一切承诺都建立在"Agent 知道自己在影子里"之上，而此前**没有任何一处**
告诉它这件事：

* 模型说"我已经改好了 / 已修复"—— 用户在真实项目里看不到任何变化；
* 用户点开工作台文件树（读的是真实项目）看到旧内容，于是认为 Agent 在瞎说；
* 需要依赖或测试时，模型不知道"影子没有 ``node_modules``"而白试一轮。

这三条都不是模型能力问题，而是**环境事实没进上下文**。环境事实属于 system 段的
独立消息（`prompt_sections.SHADOW_WORKSPACE`），不放稳定前缀：它逐轮随会话变，
拼进前缀会让前缀缓存整段失效。

## 边界

不在影子里时渲染**空串** ⇒ system 段与引入本段之前逐字相同（缓存不受影响）。
"""

from __future__ import annotations

HEADING = "## 影子工作区"

#: 影子内的行为约束（每条都对着一个真实误判）。
_BODY = (
    "你的工作目录是一个**影子工作区**：它是真实项目的一份隔离副本，"
    "你对它的改动**不会自动进入**真实项目。"
)
_RULES = (
    "据此调整你的说法与做法：\n"
    "1. 不要说\"我已经改好了\"——正确说法是\"我在影子里改好了，需要你在工作台点击"
    "「应用」才会落到真实项目\"；\n"
    "2. 用户在文件树里看到的是**真实项目**的旧内容，那不是你改错了；\n"
    "3. 依赖目录与构建产物（`node_modules` / `.venv` / `dist` …）不进影子："
    "需要时在当前工作区里安装或构建；\n"
    "4. 影子共享真实仓库的 `.git`：不要用 `git worktree` / `git gc` / "
    "`git branch -D` / `git checkout` 这类会改到真实仓库或切换上下文的命令。"
)


def render_shadow_workspace() -> str:
    """按当前会话事实渲染该段；不在影子模式时返回空串。"""
    from app.tools.context import get_tool_context

    shadow_root = str(get_tool_context("shadow_root") or "").strip()
    mode = str(get_tool_context("workspace_mode") or "").strip().lower()
    if not shadow_root and mode != "shadow":
        return ""

    lines = [HEADING, _BODY, _RULES]
    if shadow_root:
        lines.insert(1, f'你的工作目录："{shadow_root}"（影子，不是真实项目根）。')
    project = str(get_tool_context("project_root") or "").strip()
    if project:
        lines.append(f'真实项目根："{project}"。你**不要**直接读写它。')

    # 凭证隔离下密钥文件是占位：模型如果不知道，会以为自己在修一个"空配置"。
    try:
        from app.isolation_policy import policy_from_context

        policy = policy_from_context()
    except Exception:  # noqa: BLE001 — 策略读不到时省略这两行，不影响主提示
        policy = None
    if policy is not None:
        if policy.isolated_credentials:
            lines.append(
                "凭证隔离已开启：项目里的密钥文件（`.env` / `.npmrc` / 证书…）是"
                "`[redacted]` 占位，真实值不在你的可读范围内；依赖真实密钥的验证跑不了，"
                "把这一点写进结论，不要改密钥文件。"
            )
        if policy.offline:
            lines.append(
                "网络策略 offline：外部网络工具与联网的包管理器命令会被拒绝；"
                "本地缓存/离线构建仍可用。"
            )
        # git 的网络子命令是**独立**开关：它是 deny 时说清"你确实不能 fetch"，
        # 否则模型会把 git 的网络失败误判成网络策略 offline（两者原因不同、解法不同）。
        if not policy.git_online:
            lines.append(
                "git 网络命令已关闭：`git clone/fetch/pull/push` 会被拒绝，"
                "本地 git（status/add/commit/log）正常可用；需要联网时让用户开启"
                "`git 网络命令`。"
            )
    return "\n".join(lines)


__all__ = ["HEADING", "render_shadow_workspace"]
