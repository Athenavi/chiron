"""ZCode 插件命令（`commands/*.md`）注册表。

插件命令不是引擎的 `app/commands/`（那些是**动作**：切模型、压上下文）；插件命令是
**提示词模板**：正文就是发给模型的那段话，`$ARGUMENTS` 在调用时被替换。因此这里只做
「发现 + 解析 + 准入」，执行路径在前端（选中后把展开结果作为本轮消息注入）。

语义对齐 ZCode 官方约定（见 zcode-guide 的 diagnosing-commands）：

- 命令名来自文件相对路径（去掉 `.md`，子目录用 `:` 连接，转小写），必须匹配
  ``^[a-z0-9][a-z0-9_:-]{0,63}$``，否则整条丢弃；
- frontmatter 是**扁平**解析器：只认单行 `key: value`，缩进行忽略；未知键忽略；
- `description` 缺失时用正文第一行非空文本；
- `$ARGUMENTS` / `$1..$9` 由调用方替换；正文里带动态 shell（`` !`cmd` `` 或 ```! 围栏）
  的命令**不加载** —— 插件包是外部内容，命令只应是提示词，不能变成执行入口；
- 只有 `license_status == "ok"` 且校验通过（`loadable`）的包才贡献命令；
- 同名命令按 manifest 顺序**先到先得**（与 ZCode 的"先匹配者生效"一致）。

本模块只读文件，不 import MCP / UI / 技能运行时。
"""

from __future__ import annotations

import logging
import re
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from app.plugins.zcode_packages import ZcodePackage, load_packages

logger = logging.getLogger(__name__)

#: 命令名上限（与 ZCode 的 64 字符一致）。
MAX_NAME_CHARS = 64

#: 合法命令名：小写字母/数字开头，其余为小写字母、数字、`_`、`:`、`-`。
_NAME_RE = re.compile(r"^[a-z0-9][a-z0-9_:-]{0,63}$")

#: frontmatter 围栏
_FRONTMATTER_DELIM = "---"

#: 动态 shell：内联 `` !`cmd` `` 或 ```! 围栏。命中即拒绝该命令（见模块注释）。
_INLINE_SHELL_RE = re.compile(r"!\s*`")
_FENCE_SHELL_RE = re.compile(r"^\s*```!\s*$", re.MULTILINE)


class ZcodeCommandError(ValueError):
    """单个命令文件非法（名字越界 / frontmatter 坏 / 动态 shell）。"""


@dataclass(frozen=True)
class ZcodeCommand:
    """一条插件命令。"""

    name: str
    plugin: str
    version: str
    description: str
    argument_hint: str
    skills: tuple[str, ...]
    template: str
    #: 相对 commands 根的路径（posix）；只用于诊断，API 不返回本地绝对路径。
    source: str

    def descriptor(self) -> dict[str, Any]:
        """给前端的命令描述。`template` 是**未展开**的正文，展开在前端完成。"""
        return {
            "name": self.name,
            "plugin": self.plugin,
            "version": self.version,
            "description": self.description,
            "argument_hint": self.argument_hint,
            "skills": list(self.skills),
            "template": self.template,
            "source": self.source,
        }


def _strip_quotes(value: str) -> str:
    if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
        return value[1:-1]
    return value


def _split_frontmatter(text: str) -> tuple[dict[str, str], str]:
    """拆 frontmatter 与正文。

    与 `app/skill/skillmd.py` 的 YAML 子集解析器不同，这里刻意只实现**扁平**读取：
    ZCode 的命令 frontmatter 就是这么解析的（缩进行被忽略）。没有 frontmatter
    的文件整体当正文 —— 「正文非空」本身就足以成为合法命令。
    """
    norm = text.replace("\r\n", "\n").replace("\r", "\n")
    lines = norm.split("\n")
    if not lines or lines[0].strip() != _FRONTMATTER_DELIM:
        return {}, norm
    end = next(
        (i for i in range(1, len(lines)) if lines[i].strip() == _FRONTMATTER_DELIM),
        None,
    )
    if end is None:
        raise ZcodeCommandError("frontmatter is not closed by a second '---'")

    meta: dict[str, str] = {}
    for raw in lines[1:end]:
        if not raw.strip() or raw.lstrip().startswith("#"):
            continue
        # 扁平解析器：缩进行属于上一个键的续块，按上游行为忽略。
        if raw[:1].isspace():
            continue
        key, sep, value = raw.partition(":")
        if not sep:
            continue
        key = key.strip().lower()
        if key:
            meta[key] = _strip_quotes(value.strip())
    body = "\n".join(lines[end + 1 :]).lstrip("\n")
    return meta, body


def _parse_skills(raw: str) -> tuple[str, ...]:
    """`skills` 支持 `a, b` 与 `[a, b]` 两种单行写法。"""
    value = raw.strip()
    if not value:
        return ()
    if value.startswith("[") and value.endswith("]"):
        value = value[1:-1]
    return tuple(part.strip().strip("\"'") for part in value.split(",") if part.strip())


def _first_body_line(body: str) -> str:
    for line in body.splitlines():
        text = line.strip()
        if text:
            return text
    return ""


def parse_command_text(
    text: str,
    *,
    name: str,
    plugin: str,
    version: str,
    source: str,
) -> ZcodeCommand:
    """解析一个命令文件；非法抛 `ZcodeCommandError`（调用方告警跳过）。"""
    if len(name) > MAX_NAME_CHARS or not _NAME_RE.match(name):
        raise ZcodeCommandError(f"invalid command name {name!r}")

    meta, body = _split_frontmatter(text)
    template = body.strip()
    description = (meta.get("description") or "").strip() or _first_body_line(template)
    if not description:
        raise ZcodeCommandError("command has neither a description nor a non-empty body")

    if _INLINE_SHELL_RE.search(template) or _FENCE_SHELL_RE.search(template):
        raise ZcodeCommandError("dynamic shell blocks are not allowed in plugin commands")

    return ZcodeCommand(
        name=name,
        plugin=plugin,
        version=version,
        description=description,
        argument_hint=(meta.get("argument-hint") or "").strip(),
        skills=_parse_skills(meta.get("skills") or ""),
        template=template,
        source=source,
    )


def _commands_root(package: ZcodePackage) -> Path | None:
    """包的 commands 目录；越界（`..` / 绝对路径）或不存在返回 None。

    manifest 的 `commands` 是相对包目录的字符串 —— 与 `zcode_packages` 校验 `path`
    同样要防越界，否则一个坏 manifest 就能把宿主任意目录当命令源扫描。
    """
    if package.path is None or not package.commands:
        return None
    raw = Path(package.commands)
    if raw.is_absolute() or ".." in raw.parts:
        logger.warning(
            "ZCode 插件 %s@%s 的 commands=%r 越界，已忽略",
            package.name,
            package.version,
            package.commands,
        )
        return None
    target = (package.path / raw).resolve()
    try:
        target.relative_to(package.path.resolve())
    except ValueError:
        logger.warning(
            "ZCode 插件 %s@%s 的 commands=%r 越界，已忽略",
            package.name,
            package.version,
            package.commands,
        )
        return None
    if not target.is_dir():
        logger.warning(
            "ZCode 插件 %s@%s 声明了 commands=%r，但目录不存在：%s",
            package.name,
            package.version,
            package.commands,
            target,
        )
        return None
    return target


def _command_files(commands_root: Path) -> list[Path]:
    return sorted(
        (p for p in commands_root.rglob("*.md") if p.is_file()),
        key=lambda p: p.relative_to(commands_root).as_posix(),
    )


def _command_name(path: Path, commands_root: Path) -> str:
    """相对路径 → 命令名（子目录 `:` 连接）。

    大小写检查发生在**小写化之前**：ZCode 把 `.md` 里的相对路径原样当名字校验，
    大写文件名是"命令不出现"的常见原因，这里保持一致而不是悄悄宽容。
    """
    rel = path.relative_to(commands_root).with_suffix("")
    raw = ":".join(rel.parts)
    if len(raw) > MAX_NAME_CHARS or not _NAME_RE.match(raw):
        raise ZcodeCommandError(f"invalid command file name {raw!r}")
    return raw.lower()


def load_commands(root: Path | None = None) -> list[ZcodeCommand]:
    """发现并解析所有可加载包里的命令；坏文件跳过并告警（不拖垮其它命令）。"""
    out: list[ZcodeCommand] = []
    seen: set[str] = set()
    for package in load_packages(root):
        # blocked / 哈希不符的包一个命令也不贡献 —— 与技能加载同一道门禁。
        if not package.loadable:
            continue
        commands_root = _commands_root(package)
        if commands_root is None:
            continue
        for path in _command_files(commands_root):
            try:
                name = _command_name(path, commands_root)
                command = parse_command_text(
                    path.read_text(encoding="utf-8"),
                    name=name,
                    plugin=package.name,
                    version=package.version,
                    source=path.relative_to(commands_root).as_posix(),
                )
            except (OSError, UnicodeDecodeError, ZcodeCommandError) as exc:
                logger.warning(
                    "ZCode 插件命令 %s 解析失败，已跳过：%s",
                    path.name,
                    exc,
                )
                continue
            if command.name in seen:
                # 与 ZCode 的优先级一致：先发现者生效（manifest 顺序 = 发现顺序）。
                logger.warning(
                    "ZCode 插件命令 /%s 重复（%s），保留先加载的那条",
                    command.name,
                    package.name,
                )
                continue
            seen.add(command.name)
            out.append(command)
    return out


def command_descriptors(root: Path | None = None) -> list[dict[str, Any]]:
    """给 `GET /v1/commands` 的只读清单。"""
    return [command.descriptor() for command in load_commands(root)]
