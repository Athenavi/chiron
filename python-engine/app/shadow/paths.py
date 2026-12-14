"""影子工作区路径解析。

影子放在**用户沙箱根**的 ``shadows/`` 下，而不是 ``workspace/`` 内：

```
SANDBOX_ROOT/{tenant}/{user}/
  ├─ workspace/            # 画布/无项目会话、.tmp（语义不变）
  └─ shadows/{project_id}/ # 项目影子
       ├─ worktree/        # git worktree，Agent 的活动根
       ├─ meta.json
       ├─ manifest.json
       └─ journal/
```

不塞进 ``workspace/`` 的理由：画布会话的 ``safe_join`` 以 ``workspace`` 为边界，
影子若在里面，画布会话就能读到别的项目。

## 根目录优先级（D3：管理员可配）

1. **请求作用域**（`shadow_root_scope`）：Go 网关把后台设置随请求下发；
2. **`CHIRON_SHADOW_ROOT`**（部署级 env）；
3. 默认 `<sandbox>/{tenant}/{user}/shadows`。

用 ``contextvars`` 而不是模块全局变量：引擎是并发服务的，两个请求用不同的根时
全局变量会互相踩。``asyncio.to_thread`` 会复制 context，所以创建流程（在线程里跑）
也能读到正确的根。
"""

from __future__ import annotations

import contextlib
import hashlib
import os
import re
from collections.abc import Iterator
from contextvars import ContextVar
from pathlib import Path

_SAFE_COMPONENT = re.compile(r"[^A-Za-z0-9_.-]+")

#: 请求作用域的根覆盖（Go 下发的管理员设置）。空 = 未覆盖。
_SCOPE_ROOT: ContextVar[str] = ContextVar("chiron_shadow_root", default="")


def set_scope_root(raw: str | None) -> str:
    """设置本请求的影子根；返回规范化后的值（空串 = 清除）。非法值直接忽略。"""
    value = (raw or "").strip()
    if not value:
        _SCOPE_ROOT.set("")
        return ""
    problem = validate_shadow_root(value)
    if problem:
        # 非法配置不静默生效：清空覆盖，回落到 env/默认，并留下原因供 status 显示。
        _SCOPE_ROOT.set("")
        _LAST_INVALID.set(problem)
        return ""
    resolved = str(Path(value).expanduser())
    _SCOPE_ROOT.set(resolved)
    return resolved


#: 最近一次被拒绝的配置原因（`status()` 会把它带出去，避免"配了没生效"没人知道）。
_LAST_INVALID: ContextVar[str] = ContextVar("chiron_shadow_root_error", default="")


def invalid_scope_reason() -> str:
    return _LAST_INVALID.get()


@contextlib.contextmanager
def shadow_root_scope(raw: str | None) -> Iterator[str]:
    """在 with 块内使用下发的影子根（块外自动恢复）。"""
    token_root = _SCOPE_ROOT.set(_SCOPE_ROOT.get())
    token_err = _LAST_INVALID.set(_LAST_INVALID.get())
    try:
        normalized = set_scope_root(raw)
        yield normalized
    finally:
        _SCOPE_ROOT.reset(token_root)
        _LAST_INVALID.reset(token_err)


def validate_shadow_root(raw: str, *, project_root: str | Path | None = None) -> str | None:
    """校验管理员配置的影子根；返回错误文本（``None`` = 通过）。

    只做"能不能安全当根用"的判定，不做"卷好不好"的判断（那是 `clone.volume_info`）：
    * 必须是绝对路径（相对路径会被解析成进程 cwd 下的目录，随启动方式漂移）；
    * 不得落在项目根内（否则影子会被项目的 git status/搜索看到，也会被 checkpoint 收进快照）；
    * 不得落在项目的 `.git` 内；
    * 必须可创建/可写（不存在时试建，失败即拒绝）。
    """
    value = (raw or "").strip()
    if not value:
        return None
    candidate = Path(value).expanduser()
    if not candidate.is_absolute():
        return "shadow root must be an absolute path"
    try:
        resolved = candidate.resolve()
    except OSError as exc:
        return f"shadow root is not resolvable: {exc}"

    if project_root:
        try:
            project = Path(project_root).expanduser().resolve()
        except OSError:
            project = None
        if project is not None:
            # 先判 `.git`：它是项目根的**子集**，先后顺序决定用户看到哪句原因。
            # "不许在 .git 里"比"不许在项目里"更贴近他真正想干的事（把影子塞进仓库元数据）。
            try:
                resolved.relative_to(project / ".git")
                return "shadow root must not be inside the project .git directory"
            except ValueError:
                pass
            try:
                resolved.relative_to(project)
                return "shadow root must not be inside the project root"
            except ValueError:
                pass

    try:
        resolved.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        return f"shadow root is not creatable: {exc}"
    probe = resolved / ".chiron-write-probe"
    try:
        probe.write_text("ok", encoding="utf-8")
        probe.unlink()
    except OSError as exc:
        return f"shadow root is not writable: {exc}"
    return None


def shadow_root() -> Path:
    scoped = _SCOPE_ROOT.get()
    if scoped:
        return Path(scoped)
    env = (os.environ.get("CHIRON_SHADOW_ROOT") or "").strip()
    if env:
        return Path(env).expanduser().resolve()
    from app.tools.sandbox import get_sandbox_dir

    return (get_sandbox_dir() / "shadows").resolve()


def safe_component(value: str) -> str:
    raw = (value or "").strip() or "default"
    cleaned = _SAFE_COMPONENT.sub("_", raw)[:80].strip("._-") or "default"
    if cleaned != raw:
        digest = hashlib.sha256(raw.encode("utf-8")).hexdigest()[:12]
        cleaned = f"{cleaned}-{digest}"
    return cleaned


def project_shadow_dir(project_id: str) -> Path:
    return shadow_root() / safe_component(project_id)


def shadow_worktree(project_id: str) -> Path:
    return project_shadow_dir(project_id) / "worktree"


def shadow_meta_path(project_id: str) -> Path:
    return project_shadow_dir(project_id) / "meta.json"


def shadow_manifest_path(project_id: str) -> Path:
    return project_shadow_dir(project_id) / "manifest.json"


def shadow_journal_dir(project_id: str) -> Path:
    return project_shadow_dir(project_id) / "journal"
