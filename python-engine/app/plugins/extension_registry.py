"""把三种清单的描述聚成**一张表**，供诊断端点输出。

这个模块只做一件事：把"已经真实接上的东西"翻译成 ``ExtensionDescriptor``。
它**不读清单里的 ``provides``**，因为那是声明 —— 声明和事实在故障排查时是不同的东西：

- 内置包写了 ``skills: "skills"`` 但目录被删 → 事实是"没有贡献 skill"；
- 包的 3 条命令里有 1 条与先加载的包重名被丢弃 → 事实是"贡献了 2 条"；
- 部署清单写了 ``backends`` 但工厂返回 None → 事实是"这条路由不存在"。

如果诊断表照抄声明，上面三种情况都会显示成"已生效"，而这恰恰是要排查的那一类故障。

部署级的描述由加载器在**注册成功后**产出（``LoadReport.descriptors``），启动时
经 ``record_deployment_descriptors`` 登记到本模块；内置包的描述每次按需从加载结果
现算（manifest 目录可能被替换，缓存会撒谎）。
"""

from __future__ import annotations

import logging
from pathlib import Path

from app.plugins.descriptor import (
    PROVIDE_COMMAND,
    PROVIDE_SKILL,
    SOURCE_BUILTIN,
    ExtensionDescriptor,
    ExtensionIntegrity,
)

logger = logging.getLogger(__name__)

#: 启动期登记的部署级描述（进程级、重启生效 —— 与部署扩展的加载语义一致）。
_DEPLOYMENT: list[ExtensionDescriptor] = []


def record_deployment_descriptors(descriptors: list[ExtensionDescriptor] | None) -> None:
    """登记本次启动的部署级描述。重复调用以最后一次为准（重启语义）。"""
    _DEPLOYMENT.clear()
    _DEPLOYMENT.extend(descriptors or [])


def reset_deployment_descriptors() -> None:
    """清空登记（测试隔离用；生产只在进程启动时自然为空）。"""
    _DEPLOYMENT.clear()


def deployment_descriptors() -> list[ExtensionDescriptor]:
    """本次启动**实际注册成功**的部署级扩展。"""
    return list(_DEPLOYMENT)


def builtin_descriptors(root: Path | None = None) -> list[ExtensionDescriptor]:
    """内置插件包的描述，``provides`` 从技能/命令的**加载结果**反推。

    技能是否生效以 ``enabled_skill_roots`` 为准（它已含许可证与哈希门禁、目录存在性）；
    命令是否生效以 ``load_commands`` 为准（它已含重名"先到先得"的取舍）。
    两者都是加载器自己的结论，这里不重复判断 —— 重复判断必然漂移。
    """
    # 延迟导入：本模块可能被启动期代码调用，避免把插件加载链提前拉起来。
    from app.plugins.zcode_commands import load_commands
    from app.plugins.zcode_packages import enabled_skill_roots, load_packages

    try:
        skill_roots = {str(p.resolve()) for p in enabled_skill_roots(root)}
        command_plugins = {c.plugin for c in load_commands(root)}
        packages = load_packages(root)
    except Exception as exc:  # noqa: BLE001 — 诊断端点不能因内置目录异常整体失败
        logger.warning("builtin extension descriptors unavailable: %s", exc)
        return []

    out: list[ExtensionDescriptor] = []
    for pkg in packages:
        provides: list[str] = []
        if pkg.loadable and pkg.skills and pkg.path is not None:
            if str((pkg.path / pkg.skills).resolve()) in skill_roots:
                provides.append(PROVIDE_SKILL)
        if pkg.name in command_plugins:
            provides.append(PROVIDE_COMMAND)
        out.append(
            ExtensionDescriptor(
                id=pkg.name,
                version=pkg.version,
                source=SOURCE_BUILTIN,
                provides=tuple(provides),
                # 相对包目录：绝对路径进 API 等于泄露部署机目录结构。
                entry=pkg.relative_path,
                integrity=ExtensionIntegrity(sha256=pkg.sha256 or ""),
                # 内置包是**声明式**内容（技能正文 + 提示词），引擎不执行其中代码。
                executable=False,
            )
        )
    return out


def all_descriptors(root: Path | None = None) -> list[ExtensionDescriptor]:
    """引擎侧能看到的全部扩展：部署级在前（受信执行），内置包在后。"""
    return [*deployment_descriptors(), *builtin_descriptors(root)]


__all__ = [
    "all_descriptors",
    "builtin_descriptors",
    "deployment_descriptors",
    "record_deployment_descriptors",
    "reset_deployment_descriptors",
]
