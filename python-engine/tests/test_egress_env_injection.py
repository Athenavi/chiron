"""出网策略必须下发到沙箱子进程（#1 P0）。

背景：`network=offline` 过去只拦工具名（`network_tool_denial`），沙箱里的子进程
没有任何策略可见性 —— `sandboxed_env()` 的 allow 集合里既没有代理变量，也没有
`isolation_network_policy`。后果是子进程里的 `env_is_offline()` 恒为 False，
`fail_closed_network_denial` 的兜底理由永远走 "undetermined" 分支。

这组用例钉住四件事：

1. 上下文里的 offline 会被写进子进程环境；
2. 子进程**再起子进程**时，已注入的值不会被默认值覆盖（否则禁网在第二层失效）；
3. 宿主代理变量**不继承** —— 否则禁网会话多出一条现成出口；
4. 策略读取崩溃时 fail-closed（写 offline），与既有兜底约定一致。
"""

from __future__ import annotations

import pytest

from app.isolation_policy import NETWORK_ENV_KEY, NetworkPolicy, set_policy_context
from app.tools.context import set_tool_context
from app.tools.sandbox import _PROXY_ENV_KEYS, sandboxed_env


@pytest.fixture(autouse=True)
def _isolate_sandbox_root(tmp_path, monkeypatch):
    """`sandboxed_env()` 会建 HOME/TEMP 目录，别写到真实沙箱根。

    同时把工具上下文里的 `isolation` 清成 **None**（不是空 dict）：
    `_egress_env_overrides()` 用 `isinstance(raw, dict)` 区分"本回合有策略"与
    "子进程再起子进程、只有继承值"，空 dict 会被误判成前者。
    """
    monkeypatch.setenv("SANDBOX_ROOT", str(tmp_path))
    for key in (NETWORK_ENV_KEY, *_PROXY_ENV_KEYS):
        monkeypatch.delenv(key, raising=False)
    set_tool_context(isolation=None)
    yield
    set_tool_context(isolation=None)


def test_offline_policy_is_injected_into_child_env() -> None:
    set_policy_context({"network": "offline"})
    assert sandboxed_env()[NETWORK_ENV_KEY] == NetworkPolicy.OFFLINE.value


def test_default_policy_is_injected_explicitly() -> None:
    """default 也要**显式**写值：留空与写 "default" 在子进程里不可区分，
    而后者能让 `env_is_offline()` 的回答有据可查。"""
    set_policy_context(None)
    assert sandboxed_env()[NETWORK_ENV_KEY] == NetworkPolicy.DEFAULT.value


def test_inherited_policy_wins_when_context_is_absent(monkeypatch) -> None:
    """子进程再起子进程：没有工具上下文时不能把父进程注入的 offline 冲掉。"""
    monkeypatch.setenv(NETWORK_ENV_KEY, NetworkPolicy.OFFLINE.value)
    assert sandboxed_env()[NETWORK_ENV_KEY] == NetworkPolicy.OFFLINE.value


def test_context_overrides_inherited_value(monkeypatch) -> None:
    """父进程环境是旧的 offline，但本回合上下文已切回 default ⇒ 以上下文为准。"""
    monkeypatch.setenv(NETWORK_ENV_KEY, NetworkPolicy.OFFLINE.value)
    set_policy_context({"network": "default"})
    assert sandboxed_env()[NETWORK_ENV_KEY] == NetworkPolicy.DEFAULT.value


@pytest.mark.parametrize("key", _PROXY_ENV_KEYS)
def test_host_proxy_variables_are_not_inherited(monkeypatch, key: str) -> None:
    monkeypatch.setenv(key, "http://host-proxy.invalid:3128")
    set_policy_context(None)
    assert key not in sandboxed_env()


def test_policy_failure_fails_closed(monkeypatch) -> None:
    """策略判定崩溃 ≠ 用户允许联网：写 offline，而不是悄悄放行。"""
    import app.isolation_policy as policy_mod

    set_tool_context(isolation={"network": "offline"})

    def _boom() -> None:
        raise RuntimeError("policy backend down")

    monkeypatch.setattr(policy_mod, "policy_from_context", _boom)
    assert sandboxed_env()[NETWORK_ENV_KEY] == NetworkPolicy.OFFLINE.value


def test_git_environment_keeps_the_egress_policy() -> None:
    """git 子进程走 `_git_environment()`，它对 `sandboxed_env()` 做**二次白名单过滤**。

    不在 `_GIT_ENV_KEYS` 里放行这个键，注入就会在 git 分支被悄悄丢掉 —— 而 git 起的
    credential helper / ssh 恰好是最需要看到禁网策略的子进程。
    """
    from app.tools.git_tools import _git_environment

    set_policy_context({"network": "offline"})
    assert _git_environment()[NETWORK_ENV_KEY] == NetworkPolicy.OFFLINE.value
