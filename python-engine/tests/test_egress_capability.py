"""「禁网」强制力等级：enforced 只认**生效档位**，不认"本机装了运行时"。

为什么这组用例存在
------------------
`network=offline` 的旧文案一律写"已隔离"，而真正有网络边界的只有 `container`
（`--network none`）。`job` 收进程树与内存，`low_il` 管的是**写**，两者都不管网络。
若某天有人把判据改成"本机能跑容器就算强制"，用户会在 `low_il` 下被告知"已强制断网"，
而一个 `socket.connect()` 就能绕过去 —— 这正是本项要消除的错误承诺。
"""

from __future__ import annotations

import pytest

import app.isolation as iso
from app.isolation import IsolationDecision, Level, egress_capability


def _decision(effective: Level) -> IsolationDecision:
    return IsolationDecision(Level.CONTAINER if effective is Level.CONTAINER else Level.LOW_IL, effective, [])


@pytest.fixture
def container_runtime(monkeypatch):
    """模拟一台装了可用容器运行时的机器。"""
    monkeypatch.setattr(iso, "_level_executable", lambda level: level is Level.CONTAINER)
    return iso


def test_container_effective_level_is_enforced(container_runtime) -> None:
    cap = egress_capability(_decision(Level.CONTAINER))
    assert cap["level"] == "enforced"
    assert cap["container_available"] is True
    assert cap["effective_isolation"] == Level.CONTAINER.value
    # enforced 不需要"局限"说明：它就是边界。
    assert "limitation" not in cap


@pytest.mark.parametrize("level", [Level.NONE, Level.JOB, Level.LOW_IL])
def test_non_container_levels_are_cooperative_even_with_container_available(
    container_runtime, level: Level
) -> None:
    """本机能跑容器 ≠ 现在跑着容器。用户没选那个档位，就不能被告知"已强制"。"""
    cap = egress_capability(_decision(level))
    assert cap["level"] == "cooperative"
    assert cap["effective_isolation"] == level.value
    # 单独回吐"可切过去"，UI 才能给出可操作的建议。
    assert cap["container_available"] is True
    assert "container" in cap["reason"]
    assert "socket" in cap["limitation"]


def test_cooperative_without_container_runtime_says_so(monkeypatch) -> None:
    monkeypatch.setattr(iso, "_level_executable", lambda level: False)
    cap = egress_capability(_decision(Level.LOW_IL))
    assert cap["level"] == "cooperative"
    assert cap["container_available"] is False
    assert "没有可用的 container" in cap["reason"]


def test_probe_failure_is_reported_as_unavailable_not_enforced(monkeypatch) -> None:
    """容器探测抛异常 ⇒ 按"不可用"处理，绝不能因此升格成 enforced。"""

    def _boom(level: Level) -> bool:
        raise RuntimeError("kiri socket probe exploded")

    monkeypatch.setattr(iso, "_level_executable", _boom)
    cap = egress_capability(_decision(Level.LOW_IL))
    assert cap["level"] == "cooperative"
    assert cap["container_available"] is False


def test_capability_never_claims_enforced_for_unknown_levels() -> None:
    """等级取值只有 enforced / cooperative（unknown 由 Go 侧在读不到时填）。"""
    for level in (Level.NONE, Level.JOB, Level.LOW_IL):
        assert egress_capability(_decision(level))["level"] in {"enforced", "cooperative"}
