"""统一扩展描述：来源由读取方填写，``provides`` 是**事实**而非声明。

为什么这组用例存在
------------------
三种清单（部署级 / 内置 / 市场）此前各说各话，"这个扩展从哪来、贡献了什么、
有没有完整性校验"在三个页面里三种答案。统一描述的价值全在两条规则上：

1. **来源不可自报** —— 清单写 ``source: "builtin"`` 不能让它变成内置；
2. **``provides`` 由实际注册结果反推** —— 清单写 ``provides: ["provider"]``
   不能让诊断表显示它注册了 provider（P0 连校验都还没做，更不能照抄）。

第 2 条尤其重要：照抄声明会让"配了但没生效"看起来像"生效了"，而那正是要排查的故障。
"""

from __future__ import annotations

import json

import pytest

from app.plugins import extension_registry as ext_registry
from app.plugins.descriptor import (
    PROVIDE_COMMAND,
    PROVIDE_ROUTE,
    PROVIDE_SKILL,
    PROVIDE_TOOL,
    SOURCE_BUILTIN,
    SOURCE_DEPLOYMENT,
    ExtensionDescriptor,
    ExtensionIntegrity,
)
from app.plugins.extensions import DeploymentExtensions, load_deployment_extensions
from app.tools.registry import ToolRegistry

HANDLER_SRC = '''
async def echo(*, msg="", **_kw):
    return {"echo": msg}
'''

BACKEND_SRC = '''
class _ArtifactsBackend:
    async def read(self, path, *, offset=0, limit=200):
        return path


def artifacts_backend():
    return _ArtifactsBackend()
'''


# ── 描述符自身的契约 ──────────────────────────────────────────────────────


def test_unknown_source_is_rejected() -> None:
    """来源只能是三种载体之一 —— 拼写错误不能悄悄变成第四种来源。"""
    with pytest.raises(ValueError, match="unknown extension source"):
        ExtensionDescriptor(id="x", version="", source="official")


def test_unknown_capability_is_rejected() -> None:
    """能力名必须是已知集合内的值：``provider`` 不是可被描述的能力。"""
    with pytest.raises(ValueError, match="unknown extension capability"):
        ExtensionDescriptor(
            id="x", version="", source=SOURCE_DEPLOYMENT, provides=("provider",)
        )


def test_provides_is_deduplicated_and_stably_ordered() -> None:
    """集合语义：去重 + 稳定顺序，避免同一事实因清单顺序不同呈现成两种结果。"""
    desc = ExtensionDescriptor(
        id="x",
        version="",
        source=SOURCE_DEPLOYMENT,
        provides=(PROVIDE_ROUTE, PROVIDE_TOOL, PROVIDE_ROUTE),
    )
    assert desc.provides == (PROVIDE_TOOL, PROVIDE_ROUTE)


def test_integrity_omits_absent_fields() -> None:
    """空哈希 / 空签名表示「该载体不提供」，不是「校验通过」——产出时不写这些键。"""
    assert ExtensionIntegrity().to_dict() == {}
    assert ExtensionIntegrity(sha256="abc").to_dict() == {"sha256": "abc"}


# ── 部署级：source/provides 来自注册结果 ──────────────────────────────────


def test_deployment_descriptors_match_what_was_actually_registered(tmp_path):
    (tmp_path / "handlers.py").write_text(HANDLER_SRC, encoding="utf-8")
    (tmp_path / "backends.py").write_text(BACKEND_SRC, encoding="utf-8")
    # 清单**故意**自称属于内置源、且只声明 route（实际也注册了 tool）——用来证明
    # 描述符不照抄声明：source 由载体决定，provides 由注册结果反推。
    # 不能写 "provider" 这类引擎没有登记点的能力：#9 P1 起它在加载期就 fail-closed。
    (tmp_path / "extensions.json").write_text(
        json.dumps(
            {
                "source": "builtin",
                "provides": ["route"],
                "tools": [
                    {"name": "deploy_echo", "handler": "handlers.py:echo"}
                ],
                "backends": [
                    {"mount": "/artifacts/", "factory": "backends.py:artifacts_backend"}
                ],
            }
        ),
        encoding="utf-8",
    )

    report = load_deployment_extensions(
        tmp_path, registry=ToolRegistry(), extensions=DeploymentExtensions()
    )

    assert report.ok, report.errors
    by_id = {d.id: d for d in report.descriptors}
    # 与 loaded_* 一一对应 —— 诊断表不能比实际注册结果多或少一条。
    assert set(by_id) == set(report.loaded_tools) | set(report.loaded_routes)

    tool = by_id["deploy_echo"]
    assert tool.source == SOURCE_DEPLOYMENT  # 清单自称 builtin，被忽略
    assert tool.provides == (PROVIDE_TOOL,)  # 清单没声明 tool，但注册了 ⇒ 事实说了算
    assert tool.executable is True
    assert tool.entry == "handlers.py:echo"

    route = by_id["/artifacts/"]
    assert route.provides == (PROVIDE_ROUTE,)
    # id 用归一化后的挂载点，才能与 CompositeBackend.mounts 对上。
    assert route.id == "/artifacts/"


def test_failed_entries_produce_no_descriptor(tmp_path):
    """注册失败（引用无效）的条目不能进描述表：否则诊断页会为一条不存在的扩展背书。"""
    (tmp_path / "extensions.json").write_text(
        json.dumps({"tools": [{"name": "ghost", "handler": "missing.py:nope"}]}),
        encoding="utf-8",
    )

    report = load_deployment_extensions(
        tmp_path, registry=ToolRegistry(), extensions=DeploymentExtensions()
    )

    assert not report.ok
    assert report.loaded_tools == []
    assert report.descriptors == []


def test_descriptors_are_recorded_at_startup(tmp_path):
    """启动登记后诊断侧能读到；重复登记以最后一次为准（重启语义）。"""
    desc = ExtensionDescriptor(
        id="deploy_echo", version="", source=SOURCE_DEPLOYMENT, provides=(PROVIDE_TOOL,)
    )
    ext_registry.record_deployment_descriptors([desc])
    try:
        assert ext_registry.deployment_descriptors() == [desc]
        ext_registry.record_deployment_descriptors([])
        assert ext_registry.deployment_descriptors() == []
    finally:
        ext_registry.reset_deployment_descriptors()


# ── 内置包：provides 来自技能/命令的加载结果 ──────────────────────────────


def test_builtin_descriptors_carry_version_and_hash() -> None:
    descs = {d.id: d for d in ext_registry.builtin_descriptors()}
    assert "visualize" in descs, "内置清单应被读到"

    visualize = descs["visualize"]
    assert visualize.source == SOURCE_BUILTIN
    assert visualize.version, "内置包有版本，不能与部署级一样留空"
    assert visualize.integrity.sha256
    # 内置包是声明式内容：技能正文与提示词模板，引擎不执行其中代码。
    assert visualize.executable is False
    # entry 是相对包目录，绝不返回本地绝对路径。
    assert visualize.entry and not visualize.entry.startswith(("/", "\\"))


def test_builtin_provides_reflect_load_outcome_not_manifest_claims() -> None:
    descs = {d.id: d for d in ext_registry.builtin_descriptors()}

    # 许可证门禁挡住的包（office 四件套）声明了 skills，但实际一个技能都没挂上。
    for blocked in ("pdf", "documents", "presentations", "spreadsheets"):
        if blocked in descs:
            assert PROVIDE_SKILL not in descs[blocked].provides
            assert descs[blocked].provides == ()

    # 可加载的包确实贡献了技能。
    assert PROVIDE_SKILL in descs["visualize"].provides
    # 命令来源与技能来源是两次独立判断：只写声明、没有 commands 目录的包不该有 command。
    assert PROVIDE_COMMAND not in descs["visualize"].provides
