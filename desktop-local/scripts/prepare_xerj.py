"""把 ``xerj`` 节点二进制就位到 ``frontend-vue/assets/xerj/<platform>/``。

## 来源与许可

Xerj 引擎是 **Apache-2.0**，官方每个 release 发布 8 个目标：
``x86_64/aarch64`` × ``unknown-linux-musl`` / ``unknown-linux-gnu`` /
``apple-darwin`` / ``pc-windows-msvc``，每个资产旁都有 ``.sha256``。
（来源：https://xerj.org/docs/install 与 https://github.com/xerj-org/xerj）

因此**可以随安装包再分发**；但版本必须经过审批、校验必须 fail-closed。
本脚本默认向上游问 latest release，但**只采用出现在 ``ALLOWED_VERSIONS`` 白名单里的
版本**，否则回退 ``DEFAULT_VERSION`` 并告警；下载后逐个校验 SHA-256。也支持离线：

    python desktop-local/scripts/prepare_xerj.py --source D:\\tools\\xerj.exe
    XERJ_BIN=/opt/xerj/bin/xerj python desktop-local/scripts/prepare_xerj.py

升级 xerj 版本 = 把上游 tag 原文加进 ``ALLOWED_VERSIONS``（见该常量上方注释）。

## 平台键

产物目录与 `prepare_python.py` / `prepare_uv.py` 同口径：``win32-x64``、
``win32-arm64``、``darwin-x64``、``darwin-arm64``、``linux-x64``、``linux-arm64``。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import zipfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
FRONTEND_VUE = REPO_ROOT / "frontend-vue"
XERJ_ASSETS_DIR = FRONTEND_VUE / "assets" / "xerj"

REPO = "xerj-org/xerj"
#: 必须是上游 release tag 的**原文**（去掉前导 ``v``）：GitHub 的 tag 区分大小写，
#: 上游一直是小写 ``rc``。这里写 ``1.0.0-RC.102`` 时拼出的 ``v1.0.0-RC.102`` 既
#: 大小写不匹配、该版本也从未发布 —— 打包 job 直接 404。
#:
#: 这是**兜底**版本：解析 latest 失败、或 latest 尚未被审批时用它。
DEFAULT_VERSION = "1.0.0-rc.105"
#: 允许打包的版本白名单（fail-closed）。默认会去问上游 latest，但只有**在这个集合里**
#: 的版本才会被采用 —— 否则回退 ``DEFAULT_VERSION`` 并告警。这样「自动跟随 latest」
#: 不会把未审批的二进制打进安装包。
#:
#: 升级步骤：照抄 release 页的 tag 原文（``v1.0.0-rc.106`` → ``1.0.0-rc.106``），
#: 加进本集合，并同步 ``THIRD_PARTY_NOTICES.md`` 的版本列。加完当次打包就会自动切到
#: 该版本（无需再改 ``DEFAULT_VERSION``，除非希望它成为离线兜底）。
ALLOWED_VERSIONS = frozenset({"1.0.0-rc.105"})


def host_cpu() -> str:
    machine = platform.machine().lower()
    if machine in {"x86_64", "amd64"}:
        return "x86_64"
    if machine in {"aarch64", "arm64"}:
        return "aarch64"
    raise SystemExit(f"unsupported CPU: {machine} (xerj ships x86_64/aarch64)")


def target_triple(*, libc: str = "musl") -> tuple[str, str, str]:
    """返回 ``(target, ext, exe_name)``；与官方 release 资产命名一致。"""
    cpu = host_cpu()
    system = platform.system().lower()
    if system == "windows":
        return f"{cpu}-pc-windows-msvc", "zip", "xerj.exe"
    if system == "darwin":
        return f"{cpu}-apple-darwin", "tar.gz", "xerj"
    if system == "linux":
        if libc not in {"musl", "gnu"}:
            raise SystemExit("--libc must be 'musl' or 'gnu'")
        return f"{cpu}-unknown-linux-{libc}", "tar.gz", "xerj"
    raise SystemExit(f"unsupported OS: {system} (xerj ships Linux, macOS and Windows builds)")


def platform_key() -> str:
    system = platform.system().lower()
    cpu = "x64" if host_cpu() == "x86_64" else "arm64"
    if system == "windows":
        return f"win32-{cpu}"
    if system == "darwin":
        return f"darwin-{cpu}"
    if system == "linux":
        return f"linux-{cpu}"
    # 未知 OS 必须失败：早先这里直接 fallback 到 `linux-{cpu}`，于是 Plan9/FreeBSD 上
    # 会把 Linux 二进制打进包的 `linux-x64/` 目录，构建期一切正常，运行时才崩。
    raise SystemExit(f"unsupported OS: {system} (xerj ships Linux, macOS and Windows builds)")


def find_local_source(raw: str) -> Path | None:
    if raw:
        candidate = Path(raw).expanduser()
        return candidate if candidate.is_file() else None
    env = (os.environ.get("XERJ_BIN") or "").strip()
    if env:
        candidate = Path(env).expanduser()
        if candidate.is_file():
            return candidate
    found = shutil.which("xerj")
    return Path(found) if found else None


def binary_version(path: Path) -> str | None:
    """运行 ``xerj --version`` 读取真实版本；探测失败返回 None（不猜）。

    为什么不能只看存在/大小：PATH 里挂着旧版 xerj（本机 ``~/.local/bin/xerj`` 是
    1.0.0-rc.100）时，旧逻辑会把它复制进 assets 并被后续打包幂等跳过；而新版
    xerj 写出的 data-dir（format v4）rc.100 打不开 —— 运行时启动即退、xerj_* 全挂。
    因此资产与本地源都要按真实版本白名单（ALLOWED_VERSIONS）校验。
    """
    kwargs: dict[str, object] = {
        "capture_output": True,
        "text": True,
        "encoding": "utf-8",
        "errors": "replace",
        "timeout": 5,
        "check": False,
    }
    if os.name == "nt":
        kwargs["creationflags"] = int(getattr(subprocess, "CREATE_NO_WINDOW", 0))
    try:
        proc = subprocess.run([str(path), "--version"], **kwargs)
    except (OSError, subprocess.SubprocessError):
        return None
    text = f"{getattr(proc, 'stdout', '') or ''}\n{getattr(proc, 'stderr', '') or ''}"
    match = re.search(r"xerj\s+v?(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)", text)
    return match.group(1) if match else None


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _download(url: str, dest: Path) -> None:
    req = urllib.request.Request(url, headers={"User-Agent": "chiron-xerj-prepare"})
    with urllib.request.urlopen(req, timeout=60) as resp, dest.open("wb") as fh:
        shutil.copyfileobj(resp, fh)


def fetch_latest_version(*, timeout: float = 10.0) -> str:
    """问上游 latest release 的 tag 原文（去掉前导 ``v``）。

    走 ``/releases/latest`` 而不是自己排序 tag 列表：上游还发布 ``pack-*`` 这类
    与二进制无关的 prerelease，只有 GitHub 自己认定的 latest 才可信。
    """
    url = f"https://api.github.com/repos/{REPO}/releases/latest"
    req = urllib.request.Request(
        url,
        headers={
            "User-Agent": "chiron-xerj-prepare",
            "Accept": "application/vnd.github+json",
        },
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        payload = json.loads(resp.read().decode("utf-8"))
    tag = str(payload.get("tag_name") or "").strip()
    if not tag:
        raise SystemExit(f"malformed GitHub release payload from {url}: no tag_name")
    return tag[1:] if tag.startswith("v") else tag


def resolve_version(*, explicit: str = "", allow_unapproved: bool = False) -> str:
    """决定这次实际打包的 xerj 版本。

    优先级：``--version`` / ``XERJ_VERSION``（显式）> 上游 latest > ``DEFAULT_VERSION``。

    **为什么还要白名单**：默认跟随 latest 是为了不再手工改版本号，但「上游发了什么
    就打进安装包什么」等于把第三方发布节奏变成我们的发布节奏。所以只有出现在
    ``ALLOWED_VERSIONS`` 里的版本才会被采用；latest 不在白名单时回退 ``DEFAULT_VERSION``
    并告警 —— 想升级就显式把新版本加进白名单（=一次代码评审）。

    问 latest 失败（离线、GitHub API 限流）同样回退 ``DEFAULT_VERSION``：构建不能因为
    一个可选 API 抖动而红，但也不能悄悄换版本，所以两种回退都打日志。
    """
    if DEFAULT_VERSION not in ALLOWED_VERSIONS:
        # 白名单与兜底版本自相矛盾时，任何「回退」都会失败得莫名其妙。
        raise SystemExit(f"DEFAULT_VERSION {DEFAULT_VERSION} is not in ALLOWED_VERSIONS; fix the allowlist")

    if explicit:
        version = explicit[1:] if explicit.startswith("v") else explicit
        if version not in ALLOWED_VERSIONS and not allow_unapproved:
            raise SystemExit(
                f"xerj {version} is not in ALLOWED_VERSIONS {sorted(ALLOWED_VERSIONS)}; "
                "add it to the allowlist (and THIRD_PARTY_NOTICES.md) or pass --allow-unapproved"
            )
        return version

    try:
        latest = fetch_latest_version()
    except (SystemExit, Exception) as exc:  # noqa: BLE001 — 解析失败只降级，不阻断
        reason = str(exc) if isinstance(exc, SystemExit) else f"{type(exc).__name__}: {exc}"
        print(
            f"warning: could not resolve latest xerj release ({reason}); falling back to {DEFAULT_VERSION}",
            file=sys.stderr,
        )
        return DEFAULT_VERSION

    if latest in ALLOWED_VERSIONS:
        return latest
    print(
        f"warning: upstream latest xerj is {latest}, which is not approved "
        f"(ALLOWED_VERSIONS={sorted(ALLOWED_VERSIONS)}); using {DEFAULT_VERSION}. "
        "Pin it by adding the version to ALLOWED_VERSIONS.",
        file=sys.stderr,
    )
    return DEFAULT_VERSION


def _extract(asset: Path, ext: str, exe_name: str, dest_dir: Path) -> Path:
    """解压并只取出 ``xerj``/``xerj.exe``；拒绝路径穿越。"""
    with tempfile.TemporaryDirectory(prefix="xerj-extract-") as tmp:
        root = Path(tmp)
        if ext == "zip":
            with zipfile.ZipFile(asset) as zf:
                for member in zf.infolist():
                    name = Path(member.filename)
                    if name.is_absolute() or ".." in name.parts:
                        raise SystemExit(f"unsafe path in xerj zip: {member.filename}")
                zf.extractall(root)
        else:
            with tarfile.open(asset, "r:gz") as tf:
                for member in tf.getmembers():
                    name = Path(member.name)
                    if name.is_absolute() or ".." in name.parts or member.issym() or member.islnk():
                        raise SystemExit(f"unsafe entry in xerj tarball: {member.name}")
                tf.extractall(root)
        hits = [p for p in root.rglob(exe_name) if p.is_file()]
        if not hits:
            raise SystemExit(f"xerj binary not found inside {asset.name}")
        # 自建目标目录：`_extract` 也被单测/其他调用方直接使用，不能假定
        # 调用方已经 mkdir —— 否则 `shutil.copy2` 抛的是 WinError 3 这种
        # 完全指不出"是目标目录没建"的错。
        dest_dir.mkdir(parents=True, exist_ok=True)
        target = dest_dir / exe_name
        shutil.copy2(hits[0], target)
        target.chmod(0o755)
        return target


def download_release(version: str, libc: str, dest_dir: Path) -> Path:
    tag = version if version.startswith("v") else f"v{version}"
    ver = tag[1:]
    target, ext, exe_name = target_triple(libc=libc)
    base = f"https://github.com/{REPO}/releases/download/{tag}"
    asset_name = f"xerj-{ver}-{target}.{ext}"
    with tempfile.TemporaryDirectory(prefix="xerj-download-") as tmp:
        asset = Path(tmp) / asset_name
        print(f"downloading {base}/{asset_name}")
        _download(f"{base}/{asset_name}", asset)
        checksum_file = Path(tmp) / f"{asset_name}.sha256"
        _download(f"{base}/{asset_name}.sha256", checksum_file)
        expected = (checksum_file.read_text(encoding="utf-8").split() or [""])[0].lower()
        if len(expected) != 64 or any(c not in "0123456789abcdef" for c in expected):
            raise SystemExit(f"malformed checksum file for {asset_name}")
        actual = _sha256(asset)
        if actual != expected:
            raise SystemExit(f"xerj checksum mismatch: expected {expected}, got {actual}")
        return _extract(asset, ext, exe_name, dest_dir)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", default="", help="离线 xerj 二进制路径（默认 PATH/XERJ_BIN）")
    parser.add_argument("--dest", type=Path, default=XERJ_ASSETS_DIR)
    parser.add_argument(
        "--version",
        default=(os.environ.get("XERJ_VERSION") or ""),
        help=(
            "显式指定版本（照抄 release tag 原文，可带前导 v）。"
            f"默认问上游 latest 并按 ALLOWED_VERSIONS 审批，失败回退 {DEFAULT_VERSION}"
        ),
    )
    parser.add_argument("--libc", default="musl", choices=("musl", "gnu"), help="Linux C 库（默认 musl）")
    parser.add_argument("--force", action="store_true", help="已有产物也重新就位（默认跳过）")
    parser.add_argument("--optional", action="store_true", help="下载/查找失败时不返回非零")
    parser.add_argument(
        "--allow-unapproved",
        action="store_true",
        help="允许使用不在 ALLOWED_VERSIONS 里的 --version（临时排查用，勿进 CI）",
    )
    args = parser.parse_args()

    dest_dir = (args.dest / platform_key()).resolve()
    dest_dir.mkdir(parents=True, exist_ok=True)
    exe_name = "xerj.exe" if platform.system().lower() == "windows" else "xerj"
    target = dest_dir / exe_name

    # 幂等跳过：`prepare:xerj` 串在每次 `desktop:pack` 里，而 release 资产是几十 MB，
    # 每次都重下等于给每次打包加几十秒网络等待。但**不能只看存在**：旧版二进制
    # （例如 1.0.0-rc.100）留在 assets 里会被一直打进包，而新版 xerj 写出的
    # data-dir（format v4）旧版打不开 —— 运行时 xerj 启动即退，xerj_* 全不可用。
    # 所以存在还要版本在白名单内才跳过；`--force` 仍可强制重新就位。
    #
    # 判 `stat().st_size > 0` 而不只是 `exists()`：上次下载中断会留下一个 0 字节文件，
    # 那种"存在"打进包里就是"插件页写着内置、实际跑不起来"。
    if not args.force and target.is_file() and target.stat().st_size > 0:
        existing_version = binary_version(target)
        if existing_version in ALLOWED_VERSIONS:
            print(f"xerj binary already present: {target} (version {existing_version})")
            return 0
        print(
            f"existing xerj binary is version {existing_version or 'unknown'}, "
            f"not in ALLOWED_VERSIONS {sorted(ALLOWED_VERSIONS)}; re-preparing: {target}"
        )

    local = find_local_source(args.source)
    try:
        if local is not None:
            explicit = bool(args.source or (os.environ.get("XERJ_BIN") or "").strip())
            local_version = binary_version(local)
            if (
                    explicit
                    and local_version is not None
                    and local_version not in ALLOWED_VERSIONS
                    and not args.allow_unapproved
            ):
                raise SystemExit(
                    f"local xerj version {local_version} is not in ALLOWED_VERSIONS "
                    f"{sorted(ALLOWED_VERSIONS)}; pass --allow-unapproved to override"
                )
            if explicit or local_version in ALLOWED_VERSIONS:
                shutil.copy2(local, target)
                target.chmod(0o755)
                print(f"xerj binary ready (local): {target} (version {local_version or 'unknown'})")
                return 0
            print(
                f"ignoring local xerj {local} (version {local_version or 'unknown'} "
                f"not in ALLOWED_VERSIONS {sorted(ALLOWED_VERSIONS)}); downloading approved release",
                file=sys.stderr,
            )
        # 幂等跳过发生在 resolve 之前：已有产物时不必再问上游 latest（省一次 API 调用，
        # 也让离线打包不受影响）。要换版本就 `--force`，那时才会解析版本。
        version = resolve_version(explicit=args.version, allow_unapproved=args.allow_unapproved)
        download_release(version, args.libc, dest_dir)
        print(f"xerj binary ready (release {version}): {target}")
        return 0
    # 必须同时接 `SystemExit`：本文件内部的失败一律用 `raise SystemExit("原因")` 报错
    # （与 prepare_uv.py 同惯例），而 SystemExit 继承 BaseException，早先只写
    # `except Exception` 会让 `--optional` **完全失效** —— 校验失败照样以非零退出，
    # 与"本机不打算用 Xerj 也不该阻断打包"的承诺相反。
    except (SystemExit, Exception) as exc:  # noqa: BLE001 — 构建脚本要把原因说清楚
        reason = str(exc) if isinstance(exc, SystemExit) else f"{type(exc).__name__}: {exc}"
        message = f"prepare xerj failed: {reason}"
        if args.optional:
            print(f"warning: {message}", file=sys.stderr)
            return 0
        print(message, file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
