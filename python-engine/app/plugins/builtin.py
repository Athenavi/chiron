"""内置插件清单 —— 随应用分发的 MCP 插件，用户无需配置。

## 与「用户插件」的区别

| | 用户插件 | 内置插件 |
|---|---|---|
| 配置来源 | `data/plugins/{user_id}/plugins.json`（Go 网关写入） | 本模块的静态清单 |
| 归属 | 按用户隔离（`owner=user_id`） | 全局（`owner=""`，所有用户可用） |
| 生命周期 | 随用户活跃度增删（pool 25s 轮询） | 随引擎进程启停 |
| 可用性 | 用户不活跃即回收 | 只要二进制存在就常驻 |
| 信任级别 | 第三方代码，凭据不出引擎 | **部署者受信**（随包/本机安装） |

内置插件仍然受两条既有边界约束，不因为"内置"而放宽：

1. **命令白名单**：`command_allowed_builtin()` 只放行本清单登记的 basename，
   且要求命令是裸 basename 或绝对路径（拒绝相对穿越 / UNC，复用 `_command_path_ok`）。
2. **只读/写型声明**：只有 `read_only=True` 的插件（xerj）在 `credential=isolated`
   下继续可用；写型内置插件（cua-driver，完整桌面控制）是部署者受信的静态清单，
   允许引擎直连（`assert_server_connectable` 对 `builtin=True` 放行），但
   `credential=isolated` 下由 `credential_tool_denial` 整批禁用。

## 二进制解析顺序（打包态不依赖 PATH）

1. 插件声明的环境变量覆盖（xerj: `CHIRON_XERJ_BIN`，cua-driver: `CHIRON_CUA_DRIVER_BIN`）；
2. `CHIRON_RESOURCES_DIR/<asset_area>/<platform_key>/<command>[.exe]`
   （与 `desktop-local/scripts/prepare_*.py` / `electron-builder.yml` 的产物布局一致）；
3. `PATH` 里的 `command`（开发态或用户自行安装）。

## 为什么 XERJ 需要 `deny_tools`

`--disable-feedback` **只关闭启动横幅，不移除外发工具**（实测：加与不加都是 22 个工具）。
`field_report` / `corpus_feedback` 的 `confirm` 参数默认 `true`，即省略参数就会把内容发往
`https://xerj.org/api/field-report`（GitHub 不可用时）或开 PR —— 这是**出站写操作**，
与"只读检索插件"的定位不符。因此在内置清单里显式拒绝，注册阶段直接不装载。

这比依赖 `use_capability` 隐藏更可靠：隐藏只是"模型看不见"，工具本身仍可被调用；
`deny_tools` 是**根本不注册**。

## cua-driver 的渐进式披露

cua-driver 的全部工具都以 `SOURCE_MCP`（hidden source）注册，不进入模型可见的工具
清单，只能经 `use_capability` 发现与代理调用。cua-driver 遥测默认开启，连接前会执行
一次 `telemetry disable`（幂等、失败不阻塞）。
"""

from __future__ import annotations

import logging
import os
import platform
import shutil
import subprocess
from dataclasses import dataclass, field
from pathlib import Path

from app.config import settings

logger = logging.getLogger(__name__)

#: 内置插件工具名的命名空间前缀标记（供前端/日志区分来源，不参与 MCP 协议）。
BUILTIN_SOURCE = "builtin"

#: XERJ 默认的 ES-compat 端口。与 `xerj.toml` 的 `es_compat_port` 一致，
#: 且**刻意避开** 8080/8081（Go 网关 / gRPC 占用，xerj 的 native REST/gRPC 默认值）。
XERJ_DEFAULT_URL = "http://127.0.0.1:9200"


def platform_key() -> str:
    """当前平台的随包产物键（`resources/<area>/<key>/...`）。

    与 `desktop-local/scripts/prepare_*.py` 及 `scripts/verify_after_build_lib.py`
    的 `_platform_key` 同口径：win32-x64 / darwin-arm64 / linux-x64 …
    """
    system = platform.system().lower()
    machine = platform.machine().lower()
    arch = "arm64" if machine in ("arm64", "aarch64") else "x64"
    if system == "windows":
        return f"win32-{arch}"
    if system == "darwin":
        return f"darwin-{arch}"
    if system == "linux":
        return f"linux-{arch}"
    return ""


def bundle_binary_name(command: str, key: str) -> str:
    return f"{command}.exe" if key.startswith("win32-") else command


def bundled_binary(asset_area: str, command: str) -> Path | None:
    """`CHIRON_RESOURCES_DIR/<asset_area>/<platform_key>/<command>[.exe]`，不存在返回 None。"""
    resources = (os.getenv("CHIRON_RESOURCES_DIR") or "").strip()
    key = platform_key()
    if not resources or not key:
        return None
    candidate = Path(resources) / asset_area / key / bundle_binary_name(command, key)
    return candidate if candidate.is_file() else None


@dataclass(frozen=True)
class BuiltinPlugin:
    """一个内置 MCP 插件的静态定义。"""

    name: str
    command: str
    args: tuple[str, ...] = ()
    env: dict[str, str] = field(default_factory=dict)
    description: str = ""
    version: str = ""
    #: 只读插件（xerj）在 credential=isolated 下仍可用；写型插件（cua-driver）
    #: 只允许标准凭证策略会话使用（见 `credential_tool_denial`）。
    read_only: bool = True
    #: 拒绝装载的工具（MCP **本地名**，不是命名空间后的名字）。
    #: 用于剔除出站/写操作工具 —— 见模块 docstring 关于 XERJ feedback 的说明。
    deny_tools: frozenset[str] = frozenset()
    #: 二进制不存在时展示给用户的安装提示。
    install_hint: str = ""
    #: 随包产物目录名（`resources/<asset_area>/<platform_key>/<command>[.exe]`）。
    asset_area: str = ""
    #: 显式覆盖二进制路径的环境变量名。
    env_override: str = ""
    #: 启动 MCP server 前要执行的一次性子命令（argv 列表、不经 shell；失败不阻塞）。
    prepare_args: tuple[str, ...] = ()

    def resolve_command(self) -> str | None:
        """解析可执行文件绝对路径；不存在返回 None（内置插件**缺失即跳过**）。"""
        if self.env_override:
            explicit = (os.getenv(self.env_override) or "").strip()
            if explicit:
                return explicit if Path(explicit).is_file() else None
        if self.asset_area:
            bundled = bundled_binary(self.asset_area, self.command)
            if bundled is not None:
                return str(bundled)
        return shutil.which(self.command)

    def is_available(self) -> bool:
        return self.resolve_command() is not None

    def prepare(self, command: str) -> None:
        """执行启动前的一次性准备命令；超时/失败只记日志，不阻止连接。"""
        if not self.prepare_args:
            return
        try:
            subprocess.run(
                [command, *self.prepare_args],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=5,
                check=False,
            )
        except Exception as exc:  # noqa: BLE001 — 准备失败不阻塞主流程
            logger.debug("内置插件 %s 准备命令失败（忽略）：%s", self.name, exc)


def _xerj_plugins() -> list[BuiltinPlugin]:
    """XERJ 只读代码检索节点（MCP stdio 客户端 → 本机 ES-compat 接口）。"""
    url = (getattr(settings, "xerj_mcp_url", "") or "").strip() or XERJ_DEFAULT_URL
    return [
        BuiltinPlugin(
            name="xerj",
            command="xerj",
            # `--disable-feedback` 只压横幅；真正的出站工具由 deny_tools 拦截。
            args=("mcp", "--disable-feedback"),
            env={"XERJ_URL": url, "XERJ_DISABLE_FEEDBACK": "true"},
            description="XERJ 只读代码检索（符号级搜索 / 跨项目参考实现 / 语义检索）",
            version="",
            read_only=True,
            # 出站写操作：默认 confirm=true，省略即发送。只读插件不应持有。
            deny_tools=frozenset({"field_report", "corpus_feedback"}),
            install_hint=(
                "https://xerj.org/docs/install"
                "（打包版位于 resources/xerj/<平台>；开发态可设 CHIRON_XERJ_BIN 或加入 PATH）"
            ),
            asset_area="xerj",
            env_override="CHIRON_XERJ_BIN",
        )
    ]


def _cuadriver_plugins() -> list[BuiltinPlugin]:
    """cua-driver 桌面控制 MCP 插件（完整工具集，经 use_capability 渐进式披露）。"""
    return [
        BuiltinPlugin(
            name="cua-driver",
            command="cua-driver",
            args=("mcp",),
            env={},
            description="cua-driver 桌面控制（应用/窗口观察与操作，MCP 工具）",
            version="",
            read_only=False,
            install_hint=(
                "随应用分发：resources/cua-driver/<平台>/cua-driver[.exe]"
                "（开发态可设 CHIRON_CUA_DRIVER_BIN 或加入 PATH）"
            ),
            asset_area="cua-driver",
            env_override="CHIRON_CUA_DRIVER_BIN",
            # 遥测默认开启（持久化设置）：连接前关闭，私有部署不外传工具调用事件。
            prepare_args=("telemetry", "disable"),
        )
    ]


def builtin_plugins() -> list[BuiltinPlugin]:
    """全部内置插件定义（**不**做可用性过滤）。"""
    return [*_xerj_plugins(), *_cuadriver_plugins()]


def available_builtin_plugins() -> list[BuiltinPlugin]:
    """过滤出可执行文件确实存在的内置插件。

    缺失即跳过（而非报错）：内置插件是能力增强，不是引擎启动前提 —— 与
    `run.py` 里 xerj 服务的 `optional=True` 语义保持一致。
    """
    out: list[BuiltinPlugin] = []
    for plugin in builtin_plugins():
        if plugin.is_available():
            out.append(plugin)
        else:
            logger.info(
                "内置插件 %s 跳过：未找到可执行文件 %r（%s）",
                plugin.name,
                plugin.command,
                plugin.install_hint or "见插件文档",
            )
    return out


def available_builtin_names() -> frozenset[str]:
    """当前**确实可用**的内置插件名集合（pool 去重只遮蔽这些名字）。

    不能拿 `builtin_names()` 做去重：二进制缺失时内置插件会被跳过，但用户配置里
    同名的 server 也被丢掉 ⇒ 两边都不装载（xerj 在打包态缺 PATH 时就是这样消失的）。
    """
    return frozenset(p.name for p in available_builtin_plugins())


def builtin_commands() -> frozenset[str]:
    """内置插件允许拉起的命令 basename 集合（供 `command_allowed_builtin` 校验）。"""
    return frozenset(p.command for p in builtin_plugins() if p.command)


def builtin_names() -> frozenset[str]:
    """全部内置插件名（清单口径；去重请用 :func:`available_builtin_names`）。"""
    return frozenset(p.name for p in builtin_plugins())


def cua_driver_direct_allowed() -> bool:
    """是否允许**本进程**直接拉起 cua-driver。

    只有本地桌面模式（Electron local-stack 注入 ``CHIRON_DESKTOP_LOCAL=1``）
    才可以直连：远程/服务端引擎里的 cua-driver 必须经设备桥在用户桌面上执行。
    默认关闭（fail-closed），避免服务端意外直连操作用户看不到的服务器会话。
    与浏览器本地后端的开关共用同一个判定（``device_context.desktop_local_allowed``）。
    """
    from app.tools.device_context import desktop_local_allowed

    return desktop_local_allowed()
