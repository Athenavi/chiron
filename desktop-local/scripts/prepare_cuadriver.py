"""把 ``cua-driver`` 二进制就位到 ``frontend-vue/assets/cua-driver/<平台键>/``。

## 为什么随包

``CUA_DRIVER_ENABLED`` 是可选后端开关（默认关，见 ``python-engine/app/tools/cuadriver.py``）。
开启后 ``computer_*`` 改由外部 ``cua-driver`` CLI 执行；引擎按 ``CHIRON_CUA_DRIVER_BIN`` →
``<CHIRON_RESOURCES_DIR>/cua-driver/<平台键>/cua-driver[.exe]`` → PATH 查找。安装包内带
一份，开启即用。

## 来源与许可

Cua Driver 0.73.7 由 Cua AI 发布（``github.com/trycua/cua`` 的
``cua-driver-rs-v0.73.7`` release），MIT 许可。每个 release 附带 ``SHA256SUMS`` /
``checksums.txt``；本脚本下载资产并校验 SHA-256。只抽取运行所需的最小文件集
（``cua-driver``、``cua-driver-uia``、``cua-cursor-theme`` 与 ``LICENSE``），不随包
``cua_driver_sdk.dll``、Node runtime 与 ``schemas.json``。

**不打包 ``cua-perception``**（AGPL-3.0-only，见 THIRD_PARTY_NOTICES.md）。

版本白名单 fail-closed：升级时把 release 版本号加进 ``ALLOWED_VERSIONS`` 并同步
``THIRD_PARTY_NOTICES.md``。也支持离线：

    python desktop-local/scripts/prepare_cuadriver.py --source <含 cua-driver.exe 的目录或 exe>
    CUA_DRIVER_BIN=/opt/cua-driver/bin/cua-driver python desktop-local/scripts/prepare_cuadriver.py

## 平台键

与 ``prepare_xerj.py`` / ``prepare_python.py`` / ``prepare_uv.py`` 同口径。
"""

from __future__ import annotations

import argparse
import hashlib
import os
import platform
import re
import shutil
import sys
import tarfile
import tempfile
import urllib.request
import zipfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
FRONTEND_VUE = REPO_ROOT / "frontend-vue"
CUADRIVER_ASSETS_DIR = FRONTEND_VUE / "assets" / "cua-driver"

REPO = "trycua/cua"
DEFAULT_VERSION = "0.73.7"
#: 允许打包的版本白名单（fail-closed）。
ALLOWED_VERSIONS = frozenset({"0.73.7"})

#: 主可执行与必须同目录存在的配套文件（stem，不带扩展名）。
_MAIN_STEM = "cua-driver"
_REQUIRED_STEMS = ("cua-driver", "cua-driver-uia")
_BUNDLED_STEMS = ("cua-driver", "cua-driver-uia", "cua-cursor-theme")
_BUNDLED_DOCS = ("LICENSE", "THIRD_PARTY_NOTICES.md")


def platform_key() -> str:
    system = platform.system().lower()
    machine = platform.machine().lower()
    if machine in {"x86_64", "amd64"}:
        arch = "x64"
    elif machine in {"aarch64", "arm64"}:
        arch = "arm64"
    else:
        raise SystemExit(f"unsupported CPU: {machine} (cua-driver ships x86_64/aarch64 builds)")
    if system == "windows":
        return f"win32-{arch}"
    if system == "darwin":
        return f"darwin-{arch}"
    if system == "linux":
        return f"linux-{arch}"
    raise SystemExit(f"unsupported OS: {system} (cua-driver ships Linux, macOS and Windows builds)")


def release_asset() -> tuple[str, str]:
    """返回 ``(asset_platform, ext)``；与 ``cua-driver-rs-v<ver>`` release 命名一致。"""
    mapping = {
        "win32-x64": ("windows-x86_64", "zip"),
        "win32-arm64": ("windows-arm64", "zip"),
        "darwin-x64": ("darwin-x86_64", "tar.gz"),
        "darwin-arm64": ("darwin-arm64", "tar.gz"),
        "linux-x64": ("linux-x86_64", "tar.gz"),
        "linux-arm64": ("linux-arm64", "tar.gz"),
    }
    return mapping[platform_key()]


def _exe_suffix() -> str:
    return ".exe" if platform.system().lower() == "windows" else ""


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def parse_checksum(text: str, asset_name: str) -> str:
    """从 ``checksums.txt`` / ``SHA256SUMS`` 里取出指定资产的哈希。

    格式为 ``<64-hex>  <filename>``；找不到即失败（fail-closed）。
    """
    for line in text.splitlines():
        parts = line.strip().split()
        if len(parts) >= 2 and parts[-1].lstrip("*") == asset_name:
            digest = parts[0].lower()
            if len(digest) == 64 and all(c in "0123456789abcdef" for c in digest):
                return digest
    raise SystemExit(f"checksum for {asset_name} not found in upstream checksums file")


def _download(url: str, dest: Path) -> None:
    req = urllib.request.Request(url, headers={"User-Agent": "chiron-cuadriver-prepare"})
    with urllib.request.urlopen(req, timeout=120) as resp, dest.open("wb") as fh:
        shutil.copyfileobj(resp, fh)


def _wanted(name: str) -> bool:
    """只保留运行时最小集：三个可执行（按 stem）+ LICENSE/NOTICE。"""
    p = Path(name)
    if p.name in _BUNDLED_DOCS:
        return True
    suffix = ".exe" if p.name.lower().endswith(".exe") else ""
    stem = p.name[: -len(suffix)] if suffix else p.name
    return stem in _BUNDLED_STEMS and (suffix or p.suffix == "")


def _extract(asset: Path, ext: str, dest_dir: Path) -> Path:
    """解压并只拷贝最小运行集到 ``dest_dir``；拒绝路径穿越。"""
    dest_dir.mkdir(parents=True, exist_ok=True)
    copied: set[str] = set()
    with tempfile.TemporaryDirectory(prefix="cuadriver-extract-") as tmp:
        root = Path(tmp)
        if ext == "zip":
            with zipfile.ZipFile(asset) as zf:
                for member in zf.infolist():
                    candidate = Path(member.filename)
                    if candidate.is_absolute() or ".." in candidate.parts:
                        raise SystemExit(f"unsafe path in cua-driver zip: {member.filename}")
                zf.extractall(root)
        else:
            with tarfile.open(asset, "r:gz") as tf:
                for member in tf.getmembers():
                    candidate = Path(member.name)
                    if candidate.is_absolute() or ".." in candidate.parts or member.issym() or member.islnk():
                        raise SystemExit(f"unsafe entry in cua-driver tarball: {member.name}")
                tf.extractall(root)
        for hit in sorted(root.rglob("*")):
            if hit.is_file() and _wanted(hit.name) and hit.name not in copied:
                shutil.copy2(hit, dest_dir / hit.name)
                if hit.suffix.lower() == ".exe" or "." not in hit.name:
                    (dest_dir / hit.name).chmod(0o755)
                copied.add(hit.name)
    main_name = f"{_MAIN_STEM}{_exe_suffix()}"
    target = dest_dir / main_name
    if not target.is_file():
        raise SystemExit(f"cua-driver binary {main_name} not found inside {asset.name}")
    for stem in _REQUIRED_STEMS:
        if not (dest_dir / f"{stem}{_exe_suffix()}").is_file():
            raise SystemExit(f"cua-driver companion {stem}{_exe_suffix()} not found inside {asset.name}")
    return target


def download_release(version: str, dest_dir: Path) -> Path:
    ver = version[1:] if version.startswith("v") else version
    tag = f"cua-driver-rs-v{ver}"
    asset_platform, ext = release_asset()
    asset_name = f"cua-driver-rs-{ver}-{asset_platform}.{ext}"
    base = f"https://github.com/{REPO}/releases/download/{tag}"
    with tempfile.TemporaryDirectory(prefix="cuadriver-download-") as tmp:
        asset = Path(tmp) / asset_name
        print(f"downloading {base}/{asset_name}")
        _download(f"{base}/{asset_name}", asset)
        checksums = Path(tmp) / "SHA256SUMS"
        _download(f"{base}/SHA256SUMS", checksums)
        expected = parse_checksum(checksums.read_text(encoding="utf-8", errors="replace"), asset_name)
        actual = _sha256(asset)
        if actual != expected:
            raise SystemExit(f"cua-driver checksum mismatch: expected {expected}, got {actual}")
        return _extract(asset, ext, dest_dir)


def _is_complete(dest_dir: Path) -> bool:
    for stem in _REQUIRED_STEMS:
        path = dest_dir / f"{stem}{_exe_suffix()}"
        if not (path.is_file() and path.stat().st_size > 0):
            return False
    return True


def find_local_source(raw: str) -> Path | None:
    """离线源：可以是二进制文件或包含它的解压目录。"""
    candidates: list[str] = []
    if raw:
        candidates.append(raw)
    env = (os.environ.get("CUA_DRIVER_BIN") or "").strip()
    if env:
        candidates.append(env)
    for item in candidates:
        path = Path(item).expanduser()
        if path.is_dir():
            if (path / f"{_MAIN_STEM}{_exe_suffix()}").is_file():
                return path
        elif path.is_file():
            return path
    found = shutil.which("cua-driver")
    return Path(found) if found else None


def _copy_local(source: Path, dest_dir: Path, exe_suffix: str) -> None:
    dest_dir.mkdir(parents=True, exist_ok=True)
    src_dir = source if source.is_dir() else source.parent
    if source.is_file():
        shutil.copy2(source, dest_dir / f"{_MAIN_STEM}{exe_suffix}")
        (dest_dir / f"{_MAIN_STEM}{exe_suffix}").chmod(0o755)
    for stem in _BUNDLED_STEMS:
        extra = src_dir / f"{stem}{exe_suffix}"
        if extra.is_file():
            shutil.copy2(extra, dest_dir / f"{stem}{exe_suffix}")
            (dest_dir / f"{stem}{exe_suffix}").chmod(0o755)
    for doc in _BUNDLED_DOCS:
        doc_src = src_dir / doc
        if doc_src.is_file():
            shutil.copy2(doc_src, dest_dir / doc)
    if not _is_complete(dest_dir):
        raise SystemExit(f"local cua-driver source lacks {_REQUIRED_STEMS[1]}{exe_suffix}: {source}")


def _resolve_version(explicit: str, *, allow_unapproved: bool) -> str:
    if DEFAULT_VERSION not in ALLOWED_VERSIONS:
        raise SystemExit(f"DEFAULT_VERSION {DEFAULT_VERSION} is not in ALLOWED_VERSIONS; fix the allowlist")
    version = (explicit or "").strip()
    if version.startswith("v"):
        version = version[1:]
    version = version or DEFAULT_VERSION
    if version not in ALLOWED_VERSIONS and not allow_unapproved:
        raise SystemExit(
            f"cua-driver {version} is not in ALLOWED_VERSIONS {sorted(ALLOWED_VERSIONS)}; "
            "add it to the allowlist (and THIRD_PARTY_NOTICES.md) or pass --allow-unapproved"
        )
    return version


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", default="", help="离线 cua-driver 文件或解压目录（默认 CUA_DRIVER_BIN/PATH）")
    parser.add_argument("--dest", type=Path, default=CUADRIVER_ASSETS_DIR)
    parser.add_argument(
        "--version",
        default=(os.environ.get("CUA_DRIVER_VERSION") or ""),
        help=f"显式指定版本（默认 {DEFAULT_VERSION}，必须在 ALLOWED_VERSIONS 内）",
    )
    parser.add_argument("--force", action="store_true", help="已有产物也重新就位（默认跳过）")
    parser.add_argument("--optional", action="store_true", help="下载/查找失败时不返回非零")
    parser.add_argument(
        "--allow-unapproved",
        action="store_true",
        help="允许使用不在 ALLOWED_VERSIONS 里的 --version（临时排查用，勿进 CI）",
    )
    args = parser.parse_args()

    dest_dir = (args.dest / platform_key()).resolve()
    target = dest_dir / f"{_MAIN_STEM}{_exe_suffix()}"

    # 幂等跳过：主二进制与 uia 配套都在且非空才算已就位（0 字节/缺配套都重新就位）。
    if not args.force and _is_complete(dest_dir):
        print(f"cua-driver binary already present: {target}")
        return 0

    local = find_local_source(args.source)
    try:
        if local is not None:
            _copy_local(local, dest_dir, _exe_suffix())
            print(f"cua-driver binary ready (local): {target}")
            return 0
        version = _resolve_version(args.version, allow_unapproved=args.allow_unapproved)
        download_release(version, dest_dir)
        print(f"cua-driver binary ready (release {version}): {target}")
        return 0
    except (SystemExit, Exception) as exc:  # noqa: BLE001 — 构建脚本要把原因说清楚
        reason = str(exc) if isinstance(exc, SystemExit) else f"{type(exc).__name__}: {exc}"
        message = f"prepare cua-driver failed: {reason}"
        if args.optional:
            print(f"warning: {message}", file=sys.stderr)
            return 0
        print(message, file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
