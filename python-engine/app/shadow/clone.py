"""影子物化策略：卷能力探测 + 策略选择（P1）。

## 为什么先探测卷，而不是先换算法

同机同仓库实测（2410 文件 / 88.5 MB，本机）：

| 目标 | 串行 copy+hash | 8 线程 | git checkout |
|---|---|---|---|
| 健康卷（D:，NTFS，245 GB 空闲） | **3.35 s** | 3.82 s | 4.42 s（+ 并行 hash 3.79 s = 8.22 s） |
| 近满卷（C:，NTFS，4.1 GB 空闲） | 8.90 s | 5.56 s | — |

结论很反直觉但很硬：**在健康卷上，串行 copy+hash 已经是最快的**，线程池只在高延迟/近满卷
上才有收益；`git checkout` 之后就看不到内容指纹，还得再哈希一遍，整体更慢。所以这里
**不换默认策略**，而是把"卷的能力"变成可观测事实：

* `free_bytes` 太小 ⇒ 创建会慢、配额也兑现不了（本机 C: 只剩 4.1 GB，而默认配额 5 GB）；
* `fs=refs` 且与源同卷 ⇒ 未来可以走块克隆，但**默认不启用**（见下）；
* `cow=block-clone` 只作探测结果上报，策略仍是串行复制。

## 块克隆为什么不当默认

1. 只支持 ReFS（NTFS 上 `FSCTL_DUPLICATE_EXTENTS_TO_FILE` 直接 `ERROR_INVALID_FUNCTION`，
   本机实测 err=1）；
2. 逐文件 ioctl 有固定开销，本项目这种"几千个小文件"的仓库实测**更慢**（300 文件/67 MB：
   1.11 s vs 复制 0.66 s）；只有大文件才划算（28 MB：17 ms vs 34 ms）；
3. 有一个真实的**零填充**陷阱：对象还在写缓存未落盘时克隆，会把全零写进目标，且长度正确、
   内容错误、永久存在（git-lfs 报过）。要启用就必须"克隆后按 hash 复核 + 失败回落"。

所以这里只做探测与上报；真要启用时，`verify_after_clone` 的那条复核是硬前提。
"""

from __future__ import annotations

import ctypes
import os
import shutil
from dataclasses import dataclass, field
from functools import lru_cache
from pathlib import Path

#: 低于这个剩余空间就判定"近满卷"，创建速度与配额都会受影响。
TIGHT_FREE_BYTES = 8 * 1024 * 1024 * 1024

STRATEGY_SERIAL = "serial-copy"
STRATEGY_THREADED = "threaded-copy"
STRATEGY_CHECKOUT = "git-checkout"


@dataclass(frozen=True)
class VolumeInfo:
    """影子根所在卷的事实。字段全部可空（探测失败不阻断创建）。"""

    root: str = ""
    fs: str = ""  # "ntfs" | "refs" | "posix" | ""
    free_bytes: int = 0
    total_bytes: int = 0
    same_volume_as_source: bool = False
    #: "none" | "block-clone"（ReFS 同卷）| "reflink"（btrfs/xfs）| "clonefile"（APFS）
    cow: str = "none"
    #: 本机是否具备 ProjFS（Windows "Projected File System" 可选功能）。
    #: 具备 ≠ 已实现：我们只探测能力，provider 还没做（门禁与决策见
    #: `docs/desktop-local/contracts.md`）。
    projfs: bool = False
    notes: list[str] = field(default_factory=list)

    def as_dict(self) -> dict[str, object]:
        return {
            "root": self.root,
            "fs": self.fs,
            "free_bytes": self.free_bytes,
            "total_bytes": self.total_bytes,
            "same_volume_as_source": self.same_volume_as_source,
            "cow": self.cow,
            "projfs": self.projfs,
            "tight_free": 0 < self.free_bytes < TIGHT_FREE_BYTES,
            "notes": list(self.notes),
        }


def projfs_available() -> bool:
    """本机是否具备 ProjFS 运行时。

    判据用 ``System32\\ProjectedFSLib.dll`` 是否存在，而不是
    ``Get-WindowsOptionalFeature``：
    * 后者**需要管理员**，而引擎是普通用户进程（探测不该要求提权）；
    * provider 真正需要的正是这个 DLL —— 它在就说明功能已启用并可用。

    启用方式（一次性，管理员）：
    ``Enable-WindowsOptionalFeature -Online -FeatureName Client-ProjFS -NoRestart``
    """
    if os.name != "nt":
        return False
    system_root = os.environ.get("SystemRoot") or r"C:\Windows"
    return Path(system_root, "System32", "ProjectedFSLib.dll").exists()


def _volume_mount_point(path: Path) -> str:
    if os.name != "nt":
        return "/"
    buffer = ctypes.create_unicode_buffer(261)
    fn = ctypes.windll.kernel32.GetVolumePathNameW
    if not fn(str(path), buffer, len(buffer)):
        return ""
    return buffer.value


def _volume_name(path: Path) -> str:
    """卷标识；同卷判定用它（比比较盘符可靠）。

    Windows：``\\\\?\\Volume{guid}\\``；
    POSIX：``st_dev`` 的十进制串 —— 同一文件系统上的两个路径 st_dev 相同，
    跨挂载点/跨设备（bind mount 到别的设备、tmpfs、独立分区）则不同。
    探测失败返回空串，调用方按"不同卷"处理（安全侧：多一次真实复制，不谎称零拷贝）。
    """
    if os.name != "nt":
        try:
            return f"dev:{os.stat(path).st_dev}"
        except OSError:
            return ""
    mount = _volume_mount_point(path)
    if not mount:
        return ""
    buffer = ctypes.create_unicode_buffer(261)
    fn = ctypes.windll.kernel32.GetVolumeNameForVolumeMountPointW
    if not fn(mount, buffer, len(buffer)):
        return ""
    return buffer.value.lower()


def _fs_name(path: Path) -> str:
    if os.name != "nt":
        return _posix_fs_name(path)
    mount = _volume_mount_point(path)
    if not mount:
        return ""
    fs_buffer = ctypes.create_unicode_buffer(64)
    fn = ctypes.windll.kernel32.GetVolumeInformationW
    ok = fn(
        mount,
        None,
        0,
        None,
        None,
        None,
        fs_buffer,
        len(fs_buffer),
    )
    return fs_buffer.value.lower() if ok else ""


def _posix_fs_name(path: Path) -> str:
    """POSIX 侧认出文件系统类型（btrfs/xfs/ext4/apfs…）。

    刻意**不起子进程**（`stat -f` / `mount`）：那会让"探测"变成一个未经审计的执行点，
    而 `tests/test_exec_audit_inventory.py` 的正确做法是不新增豁免项。
    Linux 读 `/proc/self/mountinfo` 就够；其它 POSIX（macOS）返回 ``posix`` ——
    CoW 能力因此探测不到，表现为 ``cow=none``，是**安全侧**的降级（不谎称支持克隆）。
    """
    try:
        target = str(Path(path).resolve())
    except OSError:
        return "posix"
    mountinfo = Path("/proc/self/mountinfo")
    if not mountinfo.exists():
        return "posix"
    best_len = -1
    best_fs = ""
    try:
        with mountinfo.open("r", encoding="utf-8", errors="replace") as handle:
            for line in handle:
                fields = line.split()
                if len(fields) < 5 or "-" not in fields:
                    continue
                mount_point = fields[4]
                fstype = fields[fields.index("-") + 1] if fields.index("-") + 1 < len(fields) else ""
                if not fstype:
                    continue
                if target == mount_point or target.startswith(mount_point.rstrip("/") + "/"):
                    if len(mount_point) > best_len:
                        best_len = len(mount_point)
                        best_fs = fstype.lower()
    except OSError:
        return "posix"
    return best_fs or "posix"


def _existing_ancestor(path: Path) -> Path:
    """最近的**已存在**祖先：影子根在首次创建前并不存在，直接探测会得到空事实。"""
    current = path
    for _ in range(64):
        try:
            if current.exists():
                return current
        except OSError:
            pass
        parent = current.parent
        if parent == current:
            break
        current = parent
    return path


@lru_cache(maxsize=16)
def _probe_cached(root_str: str, source_str: str) -> VolumeInfo:
    root = Path(root_str)
    source = Path(source_str)
    probe_root = _existing_ancestor(root)
    probe_source = _existing_ancestor(source) if source_str else probe_root
    notes: list[str] = []
    try:
        usage = shutil.disk_usage(probe_root)
        free_bytes, total_bytes = usage.free, usage.total
    except OSError as exc:
        notes.append(f"disk usage unavailable: {exc}")
        free_bytes = total_bytes = 0

    fs = _fs_name(probe_root)
    root_volume = _volume_name(probe_root)
    same_volume = bool(root_volume) and root_volume == _volume_name(probe_source)
    cow = "none"
    if fs == "refs" and same_volume:
        cow = "block-clone"
    elif fs in {"btrfs", "xfs"} and same_volume:
        cow = "reflink"
    elif fs == "apfs" and same_volume:
        cow = "clonefile"

    if free_bytes and free_bytes < TIGHT_FREE_BYTES:
        notes.append(
            f"low free space on shadow volume ({free_bytes / 1024 / 1024 / 1024:.1f} GB): "
            "creation is slower on a nearly-full volume (measured 8.9s vs 3.4s for the same 88 MB tree)"
        )
    if not same_volume:
        notes.append("shadow root is on a different volume than the project; copy is required")
    projfs = projfs_available()
    if os.name == "nt":
        if not projfs:
            notes.append(
                "ProjFS is not available on this machine; the zero-copy strategy needs "
                "`Enable-WindowsOptionalFeature -Online -FeatureName Client-ProjFS`"
            )
    elif cow == "none":
        # POSIX 上没有 ProjFS（Windows 专有）：不要给出在该平台无法执行的启用命令，
        # 而是把"零拷贝为什么没生效"归因到真实条件（文件系统 / 同卷）。
        notes.append(
            "ProjFS is Windows-only and unavailable on this platform; zero-copy is off because "
            f"fs={fs or 'unknown'} with same_volume={same_volume} offers no reflink/clonefile support"
        )

    return VolumeInfo(
        root=str(root),
        fs=fs,
        free_bytes=free_bytes,
        total_bytes=total_bytes,
        same_volume_as_source=same_volume,
        cow=cow,
        projfs=projfs,
        notes=notes,
    )


def volume_info(root: Path, source: Path | None = None) -> VolumeInfo:
    """影子根所在卷的事实（带进程内缓存；探测失败返回空事实，不阻断创建）。"""
    try:
        key_root = str(Path(root).resolve())
    except OSError:
        key_root = str(root)
    try:
        key_source = str(Path(source).resolve()) if source else ""
    except OSError:
        key_source = ""
    try:
        return _probe_cached(key_root, key_source)
    except Exception:  # noqa: BLE001 — 探测是增强信息，不能拖垮创建
        return VolumeInfo(root=key_root, notes=["volume probe failed"])


def reset_cache() -> None:
    """测试用：清掉探测缓存（换卷/换配置后重新探测）。"""
    _probe_cached.cache_clear()


def choose_strategy(info: VolumeInfo) -> str:
    """选物化策略。**默认永远是串行复制**，理由见模块头。

    保留这个函数是为了让"以后要不要开线程池/块克隆"是一个**有据可查的决定**，
    而不是散落在复制循环里的 if。
    """
    if info.free_bytes and info.free_bytes < TIGHT_FREE_BYTES:
        # 近满卷上线程池实测有收益（8.90s → 5.56s），但收益来自 I/O 排队而非算法；
        # 先如实记录，不静默切换 —— 换策略要能解释给用户听。
        return STRATEGY_SERIAL
    return STRATEGY_SERIAL


__all__ = [
    "STRATEGY_CHECKOUT",
    "STRATEGY_SERIAL",
    "STRATEGY_THREADED",
    "TIGHT_FREE_BYTES",
    "VolumeInfo",
    "choose_strategy",
    "projfs_available",
    "reset_cache",
    "volume_info",
]
