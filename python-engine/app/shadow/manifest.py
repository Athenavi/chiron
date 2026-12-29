"""影子文件清单：基线、差异、密钥脱敏。

清单是 apply/drift 的**权威**，不是 git status。原因：

* untracked / ignored 配置文件不在 git 索引里，但同样属于“Agent 改了什么”；
* 依赖目录、构建产物、``.chiron`` 执行输出必须排除，否则一次 ``npm install``
  会产生几千个“改动”，apply 时把依赖当源码写回真实项目；
* 密钥文件在 ``credential=isolated`` 下只以脱敏占位存在，清单必须能区分。

路径口径：一律相对项目根、POSIX 分隔符。
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import stat
from collections.abc import Iterable
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

from app.isolation_policy import CredentialPolicy, is_secret_path

#: 与 ``git_checkpoint.NOISE_GLOBS`` 对齐的噪声目录。只用于**未跟踪**文件；
#: tracked 文件即使在 dist/ 下也保留（它可能是源码）。
NOISE_DIRS: frozenset[str] = frozenset(
    {
        ".git",
        ".chiron",
        "node_modules",
        "__pycache__",
        "venv",
        ".venv",
        "dist",
        "build",
        "target",
        "out",
        ".idea",
        ".vscode",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
        ".next",
        ".nuxt",
        ".turbo",
        ".cache",
        ".svelte-kit",
        ".parcel-cache",
        ".gradle",
        ".m2",
        "coverage",
    }
)

#: 与 ``NOISE_DIRS`` 配套的**路径前缀**噪声：目录名可能很普通（如 ``pkg``），
#: 但整个前缀是生成型依赖缓存，不该进入影子清单/差异，也不该被当作项目密钥改动。
#: 典型：Go 模块缓存 ``go/pkg/mod`` 里有第三方库测试用 ``*.pem``/``*.key``，
#: 它们不是用户的密钥文件，却会让 ``_dirty_secret_paths`` 误判"Agent 改了密钥"，
#: 从而拒绝切换 credential policy（shadow has pending edits to secret files）。
NOISE_PATH_PREFIXES: tuple[str, ...] = (
    "go/pkg/mod/",
    "go/pkg/sumdb/",
)

#: 小型 ignored 配置：影子需要它们才能跑起来，但不进 git 对象库。
IGNORED_CONFIG_NAMES: frozenset[str] = frozenset(
    {
        ".env",
        ".npmrc",
        ".netrc",
        ".python-version",
        ".tool-versions",
        ".nvmrc",
        ".node-version",
        ".ruby-version",
        ".go-version",
        ".editorconfig",
        ".env.local",
        ".env.development",
        ".env.test",
        ".env.production",
    }
)

IGNORED_CONFIG_MAX_BYTES = 256 * 1024

_ENV_LINE = re.compile(r"^(\s*(?:export\s+)?[A-Za-z_][A-Za-z0-9_]*\s*=).*$")
_INI_SECRET_LINE = re.compile(
    r"^(\s*(?:[A-Za-z0-9_.-]*(?:token|secret|password|passwd|api[_-]?key|auth)[A-Za-z0-9_.-]*)\s*[=:]\s*).*$",
    re.IGNORECASE,
)


@dataclass(frozen=True)
class FileEntry:
    #: ``""`` = **未哈希**（懒拷贝里未物化的条目）。此时只知道 `(size, mtime_ns)`，
    #: 内容判等退化为指纹判等 —— 见 `entry_matches_target` / `_content_equal`。
    #: 物化、写入、或 diff 真正需要内容判断时会补上真实 digest。
    sha256: str
    size: int
    mode: int
    tracked: bool = False
    sensitive: bool = False
    #: 文件 mtime（纳秒）。**只用于免重复哈希**的指纹：`(size, mtime_ns)` 相同就复用
    #: 已知的 sha256。判等仍以 sha256 为权威 —— 指纹只决定"要不要重算"。
    #:
    #: 为什么必须有：`status()` 每 8 秒一次（前端轮询），没有指纹时每次要把整个影子
    #: 重新哈希一遍。实测 2410 文件 / 89MB 的仓库单次 7.5 秒 —— 轮询几乎占满一个核。
    mtime_ns: int = 0

    @property
    def hashed(self) -> bool:
        """是否已经知道内容 fingerprint（sha256）。懒模式下未物化条目为 False。"""
        return bool(self.sha256)


@dataclass
class Manifest:
    version: int = 1
    files: dict[str, FileEntry] = field(default_factory=dict)

    def to_json(self) -> dict[str, Any]:
        return {
            "version": self.version,
            "files": {rel: asdict(entry) for rel, entry in sorted(self.files.items())},
        }

    @classmethod
    def from_json(cls, raw: Any) -> Manifest:
        if not isinstance(raw, dict):
            return cls()
        files: dict[str, FileEntry] = {}
        for rel, item in (raw.get("files") or {}).items():
            if not isinstance(item, dict):
                continue
            try:
                files[str(rel)] = FileEntry(
                    sha256=str(item.get("sha256") or ""),
                    size=int(item.get("size") or 0),
                    mode=int(item.get("mode") or 0),
                    tracked=bool(item.get("tracked")),
                    sensitive=bool(item.get("sensitive")),
                    # 旧 manifest（v1）没有 mtime_ns ⇒ 0 ⇒ 指纹永远不命中 ⇒ 回落到
                    # "老实哈希一遍"。兼容性优先于性能，且只影响升级后的第一轮。
                    mtime_ns=int(item.get("mtime_ns") or 0),
                )
            except (TypeError, ValueError):
                continue
        return cls(version=int(raw.get("version") or 1), files=files)


def save_manifest(path: Path, manifest: Manifest) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(manifest.to_json(), ensure_ascii=False, indent=2), encoding="utf-8")
    os.replace(tmp, path)


def load_manifest(path: Path) -> Manifest:
    try:
        return Manifest.from_json(json.loads(path.read_text(encoding="utf-8")))
    except (OSError, ValueError):
        return Manifest()


def _norm(rel: str) -> str:
    return rel.replace("\\", "/").strip("/")


def is_noise(rel: str) -> bool:
    norm = _norm(rel)
    if any(norm == prefix.rstrip("/") or norm.startswith(prefix) for prefix in NOISE_PATH_PREFIXES):
        return True
    parts = [part for part in norm.split("/") if part]
    return any(part in NOISE_DIRS for part in parts)


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def fingerprint_matches(entry: FileEntry, st: os.stat_result) -> bool:
    """``(size, mtime_ns)`` 是否与 entry 记录的一致（mtime 未知 ⇒ 永远不命中）。"""
    return (
        entry.mtime_ns != 0
        and entry.size == st.st_size
        and entry.mtime_ns == st.st_mtime_ns
    )


def entry_matches_target(entry: FileEntry, target: Path, *, digest: str | None = None) -> bool:
    """目标文件当前内容是否等于 entry 记录的内容（冲突检测用）。

    * 有 sha256：按内容判等；``digest`` 是调用方已经算好的结果，避免重复读文件。
    * 没有 sha256（懒拷贝未哈希）：只能按 ``(size, mtime_ns)`` 指纹判等。指纹不一致
      时返回 ``False`` —— 调用方按冲突中止，**绝不静默覆盖**真实仓库里的新内容。
    """
    try:
        st = target.stat()
    except OSError:
        return False
    if not stat.S_ISREG(st.st_mode):
        return False
    if entry.sha256:
        if digest is None:
            try:
                digest = _sha256(target)
            except OSError:
                return False
        return digest == entry.sha256
    return fingerprint_matches(entry, st)


def scan(
    root: Path,
    tracked: Iterable[str],
    previous: Manifest | None = None,
    *,
    fallback_root: Path | None = None,
    lazy: bool = False,
) -> Manifest:
    """扫描影子工作区，返回可应用文件清单。

    ``tracked`` 是 git 已跟踪路径集合；tracked 文件不受噪声目录过滤，避免把
    名字恰好是 ``dist``/``build`` 的源码目录静默剔掉。

    ``previous`` 是本路径上一次的清单：``(size, mtime_ns)`` 未变的文件直接复用它的
    sha256，不再重算。这是 ``status()`` 从 7.5 秒降到亚秒级的关键 —— 内容判等仍然看
    sha256（只要 mtime 变了就重算），所以正确性不依赖 mtime 的精度。

    ``fallback_root`` 只给**懒拷贝**用：未物化的路径在 ``root`` 里根本不存在，但它的
    内容与真实仓库里那份逐字节相同，于是按真实仓库读。没有它，懒模式下整树都会被报成
    "已删除"（这正是 `_tracked()` 返回 None 之外的另一条"假清单"来路）。

    ``lazy``：**未物化条目只记 `(size, mtime_ns)`，不读内容**。懒拷贝创建时全部
    tracked 文件都走 fallback，于是创建成本从"哈希 2410 文件/88MB（~3.6s）"降到
    "逐文件 stat"。之后如果真实文件指纹变了，`diff()` 用指纹把差异报成改动（不静默）；
    apply 侧再做内容级冲突判定。代价是"内容变了但 size+mtime 完全不变"无法察觉 ——
    这是懒拷贝明确的取舍，见 `lazy.py` 模块头。
    """
    root = Path(root)
    fallback = Path(fallback_root) if fallback_root is not None else None
    tracked_set = {_norm(rel) for rel in tracked}
    tracked_prefixes: set[str] = set()
    for rel in tracked_set:
        parent = rel.rsplit("/", 1)[0] if "/" in rel else ""
        while parent:
            tracked_prefixes.add(parent)
            parent = parent.rsplit("/", 1)[0] if "/" in parent else ""

    files: dict[str, FileEntry] = {}
    seen: set[str] = set()

    def _absorb(target: Path, rel: str, *, is_tracked: bool, allow_unhashed: bool) -> None:
        """把一个已存在的文件收进清单（能复用 `previous` 的 sha256 就复用）。

        ``allow_unhashed`` 只对**懒拷贝的未物化条目**为 True：此时宁可把 sha256 留空
        （只记指纹）也不读内容。影子目录里真实存在的文件（Agent 物化/改过）永远补哈希 ——
        diff/apply 要看的就是它们的内容。
        """
        try:
            st = target.stat()
        except OSError:
            return
        if not stat.S_ISREG(st.st_mode):
            return
        old = previous.files.get(rel) if previous is not None else None
        if old is not None and fingerprint_matches(old, st):
            # 指纹没变：有 digest 直接复用；懒模式下保持"未哈希"（创建/轮询的零哈希路径）。
            digest = old.sha256
            if not digest and not allow_unhashed:
                try:
                    digest = _sha256(target)
                except OSError:
                    return
        elif allow_unhashed and (old is None or not old.sha256):
            # 还没有可信的基线 digest：不哈希，交给 `diff()` 用指纹判定。
            digest = ""
        else:
            # 基线有 digest 但指纹变了：必须在这次 stat 之后读一遍内容，否则无法判断
            # "只是 touch 了一下"还是"真的改了"。
            try:
                digest = _sha256(target)
            except OSError:
                return
        files[rel] = FileEntry(
            sha256=digest,
            size=st.st_size,
            mode=stat.S_IMODE(st.st_mode),
            tracked=is_tracked,
            sensitive=is_secret_path(rel),
            mtime_ns=st.st_mtime_ns,
        )

    for dirpath, dirnames, filenames in os.walk(root):
        current = Path(dirpath)
        try:
            rel_dir = current.relative_to(root).as_posix()
        except ValueError:
            continue
        rel_dir = "" if rel_dir == "." else _norm(rel_dir)
        kept_dirs: list[str] = []
        for name in dirnames:
            child_rel = f"{rel_dir}/{name}" if rel_dir else name
            if name in {".git", ".chiron"}:
                continue
            if is_noise(child_rel) and child_rel not in tracked_prefixes:
                continue
            kept_dirs.append(name)
        dirnames[:] = kept_dirs
        for name in filenames:
            rel = f"{rel_dir}/{name}" if rel_dir else name
            rel = _norm(rel)
            if not rel or rel == ".git" or rel.startswith(".git/"):
                continue
            if rel.startswith(".chiron/") or rel == ".chiron":
                continue
            is_tracked = rel in tracked_set
            if not is_tracked and is_noise(rel):
                continue
            seen.add(rel)
            _absorb(root / rel, rel, is_tracked=is_tracked, allow_unhashed=False)

    # 懒拷贝：未物化的 tracked 文件按真实仓库读（内容 == base，语义不变）。
    if fallback is not None:
        for rel in tracked_set:
            if rel in seen:
                continue
            candidate = fallback / rel
            try:
                # 符号链接 / submodule 在 v1 不物化（`_copy_tracked` 同样跳过）：
                # 把它们写进清单只会让「物化全部」之后凭空多出 N 条"已删除"。
                # 非普通文件由 `_absorb` 的 S_ISREG 判定兜住，这里不重复 stat。
                if candidate.is_symlink():
                    continue
            except OSError:
                continue
            _absorb(candidate, rel, is_tracked=True, allow_unhashed=lazy)
    return Manifest(files=files)


@dataclass
class Change:
    path: str
    kind: str  # added | modified | deleted
    tracked: bool = False
    sensitive: bool = False
    size: int = 0


def _content_equal(old: FileEntry, new: FileEntry) -> bool:
    """两条 entry 是否代表同一份内容（允许未哈希条目）。

    * 双方都有 sha256：内容判等。
    * 只有一侧有：无法证明相同 ⇒ 按"不同"处理（保守：宁可报改动，也不能静默吞掉）。
    * 双方都没有（懒拷贝创建 / 未改动）：用 ``(size, mtime_ns)`` 指纹判等。
    """
    if old.sha256 and new.sha256:
        return old.sha256 == new.sha256
    if old.sha256 or new.sha256:
        return False
    return old.size == new.size and old.mtime_ns != 0 and old.mtime_ns == new.mtime_ns


def diff(base: Manifest, current: Manifest) -> list[Change]:
    changes: list[Change] = []
    for rel, entry in current.files.items():
        old = base.files.get(rel)
        if old is None:
            changes.append(
                Change(rel, "added", entry.tracked, entry.sensitive, entry.size)
            )
        elif not _content_equal(old, entry):
            changes.append(
                Change(rel, "modified", entry.tracked, entry.sensitive, entry.size)
            )
    for rel, old in base.files.items():
        if rel not in current.files:
            changes.append(Change(rel, "deleted", old.tracked, old.sensitive, old.size))
    changes.sort(key=lambda item: item.path)
    return changes


def is_ignored_config_name(rel: str) -> bool:
    base = _norm(rel).rsplit("/", 1)[-1].lower()
    return base in IGNORED_CONFIG_NAMES or base.startswith(".env.")


def redact_bytes(rel: str, data: bytes) -> bytes:
    """把密钥文件内容替换成占位符。

    ``.env`` 保留 key（Agent 需要知道有哪些配置项），值变 ``[redacted]``；
    其他密钥文件整体占位，避免二进制/复杂格式解析失败时把真实内容漏出去。
    """
    base = _norm(rel).rsplit("/", 1)[-1].lower()
    if base == ".env" or base.startswith(".env."):
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            return b"[redacted by Chiron credential policy]\n"
        out: list[str] = []
        for line in text.splitlines(keepends=True):
            stripped = line.rstrip("\r\n")
            if not stripped.strip() or stripped.lstrip().startswith("#"):
                out.append(line)
                continue
            match = _ENV_LINE.match(stripped)
            newline = line[len(stripped):]
            if match:
                out.append(f"{match.group(1)}[redacted]{newline}")
            else:
                # 非标准行（多行值续行、`KEY: value`、JSON 片段…）整行占位，
                # 宁可丢掉格式也不要漏出值。
                out.append(f"[redacted]{newline}")
        return "".join(out).encode("utf-8")
    if base in {".npmrc", ".netrc"}:
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            return b"[redacted by Chiron credential policy]\n"
        out = []
        for line in text.splitlines(keepends=True):
            stripped = line.rstrip("\r\n")
            match = _INI_SECRET_LINE.match(stripped)
            if match:
                newline = line[len(stripped):]
                out.append(f"{match.group(1)}[redacted]{newline}")
            elif base == ".netrc" and stripped.strip() and not stripped.lstrip().startswith("#"):
                # netrc 是自由格式：整行占位最安全
                newline = line[len(stripped):]
                out.append(f"[redacted]{newline}")
            else:
                out.append(line)
        return "".join(out).encode("utf-8")
    return b"[redacted by Chiron credential policy]\n"


@dataclass(frozen=True)
class Copied:
    """一次复制的结果：内容指纹与元数据当场取出，**不再二次扫描**。

    为什么返回它而不是 `True`：复制时字节已经流过一遍，顺手哈希是免费的；而
    ``scan()`` 事后重读同一批文件实测要 8.7 秒（2410 文件 / 89MB）。
    """

    sha256: str
    size: int
    mode: int
    mtime_ns: int


def _write_and_hash(dst: Path, chunks: Iterable[bytes]) -> tuple[str, int]:
    digest = hashlib.sha256()
    size = 0
    dst.parent.mkdir(parents=True, exist_ok=True)
    with dst.open("wb") as handle:
        for chunk in chunks:
            digest.update(chunk)
            handle.write(chunk)
            size += len(chunk)
    return digest.hexdigest(), size


def _file_chunks(path: Path, block: int = 1024 * 1024) -> Iterable[bytes]:
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(block)
            if not chunk:
                break
            yield chunk


def copy_or_redact(
    src: Path,
    dst: Path,
    rel: str,
    *,
    credential_policy: CredentialPolicy,
) -> Copied | None:
    """复制一个文件到影子；isolated 下对密钥路径写脱敏占位。

    **复制与哈希同一遍**：写入的字节就是要被记进 manifest 的字节（脱敏时是占位内容，
    不是源文件），所以返回值直接可用于构建清单 —— 创建影子时省掉整轮 `scan()`。

    这里刻意**不做 `copystat`**：实测 `copystat` + 每文件 `Path.resolve()` 让
    "复制 2410 个文件/88MB" 从 8 秒涨到 24 秒，而它换来的只有"影子文件 mtime 与源
    相同"—— 指纹只需要 mtime 在两次扫描之间**稳定**，不需要与真实项目一致。
    mode 仍然如实复制（可执行位在 apply 时要还原）。
    """
    try:
        src_stat = src.stat()
        if is_secret_path(rel) and credential_policy is CredentialPolicy.ISOLATED:
            data = redact_bytes(rel, src.read_bytes())
            digest, size = _write_and_hash(dst, (data,))
        else:
            digest, size = _write_and_hash(dst, _file_chunks(src))
            if stat.S_IMODE(src_stat.st_mode) != stat.S_IMODE(dst.stat().st_mode):
                try:
                    os.chmod(dst, stat.S_IMODE(src_stat.st_mode))
                except OSError:
                    pass
        st = dst.stat()
        return Copied(
            sha256=digest,
            size=size,
            mode=stat.S_IMODE(st.st_mode),
            mtime_ns=st.st_mtime_ns,
        )
    except OSError:
        return None
