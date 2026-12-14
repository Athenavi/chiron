"""Bundled ZCode plugin packages.

ZCode 插件是 `plugin.json + skills/ + commands/ + mcpServers + ui.surfaces` 的捆绑包。
这里先实现**只读加载与许可证门禁**：

- `manifest.json` 固定版本、许可证与树哈希；
- 只有 `license_status == "ok"` 的包才会把 `skills/` 挂到内置技能源；
- `blocked` 的包（office 四件套）保留描述给 UI 展示，但一个技能也不加载；
- 包目录/哈希校验失败时 fail-closed（不加载），并留下可见的 warning。

真正的 MCP / commands / ui 运行时在后续阶段接入；本模块刻意不 import 它们，
避免技能列表被一个未实现的插件能力拖垮。
"""

from __future__ import annotations

import hashlib
import json
import logging
import os
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

logger = logging.getLogger(__name__)

#: 内置插件包目录的环境变量覆盖（测试注入 / 容器只发布 python-engine 时使用）。
BUNDLED_PLUGINS_ENV = "CHIRON_ZCODE_PLUGINS_PATH"

#: manifest 结构版本。不匹配即整体拒绝，避免用旧解析器读新字段。
SCHEMA_VERSION = 1

#: 允许的许可证状态；只有 `ok` 会进入运行面。
LICENSE_OK = "ok"
LICENSE_BLOCKED = "blocked"


@dataclass(frozen=True)
class ZcodePackage:
    """manifest 中一条插件包描述。"""

    name: str
    version: str
    license: str
    license_status: str
    tier: str
    path: Path | None
    skills: str | None
    commands: str | None
    mcp: dict[str, Any] | None
    ui: dict[str, Any] | None
    sha256: str | None
    blocked_reason: str = ""
    load_error: str = ""
    #: manifest 里的相对包目录（``visualize/0.1.2``）。诊断/描述用它可以不返回
    #: 本地绝对路径 —— 绝对路径进 API 等于泄露部署机目录结构。
    relative_path: str = ""

    @property
    def loadable(self) -> bool:
        return (
            self.license_status == LICENSE_OK
            and self.path is not None
            and not self.load_error
        )

    def descriptor(self) -> dict[str, Any]:
        """给 API / 前端的最小描述；不返回本地绝对路径。"""
        return {
            "name": self.name,
            "version": self.version,
            "license": self.license,
            "license_status": self.license_status,
            "tier": self.tier,
            "skills": self.skills,
            "commands": self.commands,
            "mcp": self.mcp is not None,
            "ui": self.ui is not None,
            "ui_meta": self.ui,
            "sha256": self.sha256,
            "loadable": self.loadable,
            "blocked_reason": self.blocked_reason,
            "load_error": self.load_error,
        }


@dataclass
class _CacheEntry:
    mtime_ns: int
    packages: list[ZcodePackage] = field(default_factory=list)


_CACHE: dict[tuple[str, bool], _CacheEntry] = {}


def bundled_plugins_root() -> Path | None:
    """内置 ZCode 插件包根目录；不存在返回 None（不抛）。"""
    override = os.getenv(BUNDLED_PLUGINS_ENV, "").strip()
    if override:
        root = Path(override)
    else:
        # 本文件在 python-engine/app/plugins/ 下，parents[3] 是仓库根。
        root = Path(__file__).resolve().parents[3] / "bundled" / "zcode-plugins"
    if not root.is_dir():
        logger.warning("ZCode 插件包目录不存在：%s（内置插件技能不会加载）", root)
        return None
    return root


def tree_hash(package_dir: Path) -> str:
    """目录树哈希：相对路径 + 文件字节，排序后 SHA256。

    文本文件先归一化 CRLF → LF：仓库开了 `core.autocrlf` 时，checkout 会把
    vendored 文本改成 CRLF；不归一化的话“文件没变”也会被判成哈希不符。
    二进制文件（含 NUL）保持原始字节。

    **按 POSIX 相对路径字符串排序**，不能直接 `sorted(Path)`：WindowsPath 的比较
    会忽略大小写，Linux 上则区分大小写。包内同时有 `LICENSE` 与 `calendar.*`
    这类路径时，两个平台会得到不同顺序，同一个包算出不同哈希。

    只用于发现“文件被换过”，不是签名；签名/来源校验在发布流程做。
    """
    digest = hashlib.sha256()
    entries = sorted(
        (
            (file.relative_to(package_dir).as_posix(), file)
            for file in package_dir.rglob("*")
            if file.is_file()
        ),
        key=lambda item: item[0],
    )
    for rel, file in entries:
        digest.update(rel.encode("utf-8"))
        digest.update(b"\0")
        data = file.read_bytes()
        if b"\0" not in data:
            data = data.replace(b"\r\n", b"\n")
        digest.update(data)
        digest.update(b"\0")
    return digest.hexdigest()


def _safe_package_dir(root: Path, raw: str) -> Path | None:
    """把 manifest 的相对 path 解析到 root 内；越界/绝对路径返回 None。"""
    rel = Path(raw)
    if rel.is_absolute() or ".." in rel.parts:
        return None
    target = (root / rel).resolve()
    try:
        target.relative_to(root.resolve())
    except ValueError:
        return None
    return target if target.is_dir() else None


def _parse_package(raw: Any, root: Path, *, verify: bool) -> ZcodePackage | None:
    if not isinstance(raw, dict):
        logger.warning("ZCode 插件 manifest 条目不是对象，已跳过")
        return None
    name = str(raw.get("name") or "").strip()
    version = str(raw.get("version") or "").strip()
    license_name = str(raw.get("license") or "").strip()
    status = str(raw.get("license_status") or "").strip()
    if not name or not version or not license_name or status not in {LICENSE_OK, LICENSE_BLOCKED}:
        logger.warning("ZCode 插件 manifest 条目缺字段，已跳过：%r", raw)
        return None

    raw_path = str(raw.get("path") or "").strip()
    package_dir = _safe_package_dir(root, raw_path) if raw_path else None
    load_error = ""
    if raw_path and package_dir is None:
        load_error = "package path missing or outside bundled root"

    expected_hash = str(raw.get("sha256") or "").strip()
    if verify and package_dir is not None:
        if expected_hash:
            actual = tree_hash(package_dir)
            if actual != expected_hash:
                load_error = f"sha256 mismatch: expected {expected_hash}, got {actual}"
        else:
            # 有内容目录却缺摘要 = 这个包的字节完全没校验过，装了什么都防不住。
            # **只告警不拒绝**是刻意选择（EXT-2 已决策）：唯一缺摘要的四个条目
            # （pdf/documents/presentations/spreadsheets）都是 `license_status: blocked`
            # 且没有 `path`，走不到这里；真走到这里说明有人新加了一个有内容但忘了
            # 算摘要的包，拒绝加载会让它从插件列表里消失、UI 连"为什么没启用"都
            # 没法展示。降级成告警 + 日志可见，比静默可用或静默消失都好。
            logger.warning(
                "ZCode 插件包 %s@%s 有内容目录但缺 sha256，未做完整性校验：%s",
                name,
                version,
                package_dir,
            )

    skills = raw.get("skills")
    commands = raw.get("commands")
    mcp = raw.get("mcp")
    ui = raw.get("ui")
    return ZcodePackage(
        name=name,
        version=version,
        license=license_name,
        license_status=status,
        tier=str(raw.get("tier") or "skill"),
        path=package_dir,
        skills=str(skills) if isinstance(skills, str) and skills else None,
        commands=str(commands) if isinstance(commands, str) and commands else None,
        mcp=mcp if isinstance(mcp, dict) else None,
        ui=ui if isinstance(ui, dict) else None,
        sha256=expected_hash or None,
        blocked_reason=str(raw.get("blocked_reason") or ""),
        load_error=load_error,
        relative_path=raw_path,
    )


def _load_uncached(root: Path, *, verify: bool) -> list[ZcodePackage]:
    manifest_path = root / "manifest.json"
    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        logger.warning("ZCode 插件 manifest 不存在：%s", manifest_path)
        return []
    except (OSError, ValueError) as exc:
        logger.warning("ZCode 插件 manifest 读取失败：%s（%s）", manifest_path, exc)
        return []

    if not isinstance(manifest, dict) or manifest.get("schema_version") != SCHEMA_VERSION:
        logger.warning(
            "ZCode 插件 manifest schema_version 不匹配（期望 %s）：%s",
            SCHEMA_VERSION,
            manifest_path,
        )
        return []

    entries = manifest.get("plugins")
    if not isinstance(entries, list):
        logger.warning("ZCode 插件 manifest 缺少 plugins 数组：%s", manifest_path)
        return []

    out: list[ZcodePackage] = []
    for raw in entries:
        parsed = _parse_package(raw, root, verify=verify)
        if parsed is not None:
            if parsed.load_error:
                logger.warning(
                    "ZCode 插件包 %s@%s 校验失败，不加载：%s",
                    parsed.name,
                    parsed.version,
                    parsed.load_error,
                )
            out.append(parsed)
    return out


def load_packages(root: Path | None = None, *, verify: bool = True) -> list[ZcodePackage]:
    """读取 manifest 并返回全部条目（含 blocked）。

    结果按 manifest 的 mtime 缓存；manifest 没变时不会重复算树哈希（design 包约 5.7MB）。
    """
    resolved = root or bundled_plugins_root()
    if resolved is None:
        return []
    manifest_path = resolved / "manifest.json"
    try:
        mtime = manifest_path.stat().st_mtime_ns
    except OSError:
        mtime = 0
    key = (str(resolved.resolve()), verify)
    cached = _CACHE.get(key)
    if cached is not None and cached.mtime_ns == mtime:
        return cached.packages
    packages = _load_uncached(resolved, verify=verify)
    _CACHE[key] = _CacheEntry(mtime_ns=mtime, packages=packages)
    return packages


def enabled_skill_roots(root: Path | None = None) -> list[Path]:
    """可加载包的 `skills/` 目录列表；blocked / 校验失败 / 路径越界一律跳过。"""
    out: list[Path] = []
    for pkg in load_packages(root):
        if not pkg.loadable or not pkg.skills or pkg.path is None:
            continue
        skill_root = pkg.path / pkg.skills
        if skill_root.is_dir():
            out.append(skill_root)
        else:
            logger.warning(
                "ZCode 插件 %s@%s 声明了 skills=%r，但目录不存在：%s",
                pkg.name,
                pkg.version,
                pkg.skills,
                skill_root,
            )
    return out


def package_descriptors(root: Path | None = None) -> list[dict[str, Any]]:
    """给前端/管理端的插件包列表（包含 blocked，便于展示“为什么没启用”）。"""
    return [pkg.descriptor() for pkg in load_packages(root)]
