"""把 ``ripgrep`` 二进制就位到 ``frontend-vue/assets/ripgrep/<平台键>/``。

## 为什么随包

``RIPGREP_ENABLED`` 是可选后端开关（默认关，见 ``python-engine/app/tools/ripgrep.py``）。
开启后引擎从 ``CHIRON_RG_BIN`` → ``<CHIRON_RESOURCES_DIR>/ripgrep/<平台键>/rg[.exe]`` → PATH
的顺序找 ``rg``。安装包里没有 PATH 可配，所以随包提供是「装完即开即用」的唯一路径。

## 来源与许可

ripgrep 16.0.0 由 BurntSushi 发布，MIT / Unlicense 双许可；每个 release 资产旁有
``.sha256`` 文件。版本必须经过审批（``ALLOWED_VERSIONS``，fail-closed），下载后校验
SHA-256。也支持离线：

    python desktop-local/scripts/prepare_ripgrep.py --source D:\\tools\\rg.exe
    RIPGREP_BIN=/opt/rg/bin/rg python desktop-local/scripts/prepare_ripgrep.py

升级版本 = 把 release tag 原文加进 ``ALLOWED_VERSIONS``，并同步
``THIRD_PARTY_NOTICES.md``。

## 平台键

与 ``prepare_xerj.py`` / ``prepare_python.py`` / ``prepare_uv.py`` 同口径：
``win32-x64``、``win32-arm64``、``darwin-x64``、``darwin-arm64``、``linux-x64``、``linux-arm64``。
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
RIPGREP_ASSETS_DIR = FRONTEND_VUE / "assets" / "ripgrep"

REPO = "BurntSushi/ripgrep"
DEFAULT_VERSION = "16.0.0"
#: 允许打包的版本白名单（fail-closed）。升级时照抄 release tag 原文并同步声明。
ALLOWED_VERSIONS = frozenset({"16.0.0"})

_SHA256_RE = re.compile(r"\b[0-9a-fA-F]{64}\b")


def platform_key() -> str:
    system = platform.system().lower()
    machine = platform.machine().lower()
    if machine in {"x86_64", "amd64"}:
        arch = "x64"
    elif machine in {"aarch64", "arm64"}:
        arch = "arm64"
    else:
        raise SystemExit(f"unsupported CPU: {machine} (ripgrep ships x86_64/aarch64 builds)")
    if system == "windows":
        return f"win32-{arch}"
    if system == "darwin":
        return f"darwin-{arch}"
    if system == "linux":
        return f"linux-{arch}"
    raise SystemExit(f"unsupported OS: {system} (ripgrep ships Linux, macOS and Windows builds)")


def target_triple() -> tuple[str, str, str]:
    """返回 ``(target, ext, exe_name)``；与官方 release 资产命名一致。"""
    key = platform_key()
    mapping = {
        "win32-x64": ("x86_64-pc-windows-msvc", "zip", "rg.exe"),
        "win32-arm64": ("aarch64-pc-windows-msvc", "zip", "rg.exe"),
        "darwin-x64": ("x86_64-apple-darwin", "tar.gz", "rg"),
        "darwin-arm64": ("aarch64-apple-darwin", "tar.gz", "rg"),
        # Linux 用 musl 静态构建：不依赖构建机/目标机的 glibc 版本。
        "linux-x64": ("x86_64-unknown-linux-musl", "tar.gz", "rg"),
        "linux-arm64": ("aarch64-unknown-linux-musl", "tar.gz", "rg"),
    }
    return mapping[key]


def exe_name() -> str:
    return "rg.exe" if platform.system().lower() == "windows" else "rg"


def find_local_source(raw: str) -> Path | None:
    if raw:
        candidate = Path(raw).expanduser()
        return candidate if candidate.is_file() else None
    env = (os.environ.get("RIPGREP_BIN") or "").strip()
    if env:
        candidate = Path(env).expanduser()
        if candidate.is_file():
            return candidate
    found = shutil.which("rg")
    return Path(found) if found else None


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _parse_sha256(text: str) -> str:
    """从上游 ``.sha256`` 文本里取哈希。

    ripgrep 的 ``.sha256`` 是 CertUtil 输出（``SHA256 hash of <name>:`` / 哈希行 /
    ``CertUtil: -hashfile command completed successfully.``），不是 ``sha256sum`` 的
    ``<hash>  <name>`` 单行格式。提取第一个 64 位十六进制串，两种格式都能解析。
    """
    match = _SHA256_RE.search(text)
    if not match:
        raise SystemExit("malformed ripgrep .sha256 file: no 64-hex digest found")
    return match.group(0).lower()


def _download(url: str, dest: Path) -> None:
    req = urllib.request.Request(url, headers={"User-Agent": "chiron-ripgrep-prepare"})
    with urllib.request.urlopen(req, timeout=120) as resp, dest.open("wb") as fh:
        shutil.copyfileobj(resp, fh)


def _extract(asset: Path, ext: str, name: str, dest_dir: Path) -> Path:
    """解压并只取出 ``rg``/``rg.exe``；拒绝路径穿越。"""
    with tempfile.TemporaryDirectory(prefix="ripgrep-extract-") as tmp:
        root = Path(tmp)
        if ext == "zip":
            with zipfile.ZipFile(asset) as zf:
                for member in zf.infolist():
                    candidate = Path(member.filename)
                    if candidate.is_absolute() or ".." in candidate.parts:
                        raise SystemExit(f"unsafe path in ripgrep zip: {member.filename}")
                zf.extractall(root)
        else:
            with tarfile.open(asset, "r:gz") as tf:
                for member in tf.getmembers():
                    candidate = Path(member.name)
                    if candidate.is_absolute() or ".." in candidate.parts or member.issym() or member.islnk():
                        raise SystemExit(f"unsafe entry in ripgrep tarball: {member.name}")
                tf.extractall(root)
        hits = [p for p in root.rglob(name) if p.is_file()]
        if not hits:
            raise SystemExit(f"ripgrep binary {name} not found inside {asset.name}")
        dest_dir.mkdir(parents=True, exist_ok=True)
        target = dest_dir / name
        shutil.copy2(hits[0], target)
        target.chmod(0o755)
        return target


def download_release(version: str, dest_dir: Path) -> Path:
    ver = version[1:] if version.startswith("v") else version
    # ripgrep 的 release tag 不带 v 前缀（release 页即 `releases/tag/16.0.0`）；
    # 拼成 `v16.0.0` 会 404。
    tag = ver
    target, ext, name = target_triple()
    asset_name = f"ripgrep-{ver}-{target}.{ext}"
    base = f"https://github.com/{REPO}/releases/download/{tag}"
    with tempfile.TemporaryDirectory(prefix="ripgrep-download-") as tmp:
        asset = Path(tmp) / asset_name
        print(f"downloading {base}/{asset_name}")
        _download(f"{base}/{asset_name}", asset)
        checksum_file = Path(tmp) / f"{asset_name}.sha256"
        _download(f"{base}/{asset_name}.sha256", checksum_file)
        expected = _parse_sha256(checksum_file.read_text(encoding="utf-8", errors="replace"))
        actual = _sha256(asset)
        if actual != expected:
            raise SystemExit(f"ripgrep checksum mismatch: expected {expected}, got {actual}")
        return _extract(asset, ext, name, dest_dir)


def _resolve_version(explicit: str, *, allow_unapproved: bool) -> str:
    if DEFAULT_VERSION not in ALLOWED_VERSIONS:
        raise SystemExit(f"DEFAULT_VERSION {DEFAULT_VERSION} is not in ALLOWED_VERSIONS; fix the allowlist")
    version = (explicit or "").strip()
    if version.startswith("v"):
        version = version[1:]
    version = version or DEFAULT_VERSION
    if version not in ALLOWED_VERSIONS and not allow_unapproved:
        raise SystemExit(
            f"ripgrep {version} is not in ALLOWED_VERSIONS {sorted(ALLOWED_VERSIONS)}; "
            "add it to the allowlist (and THIRD_PARTY_NOTICES.md) or pass --allow-unapproved"
        )
    return version


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", default="", help="离线 rg 二进制路径（默认 PATH/RIPGREP_BIN）")
    parser.add_argument("--dest", type=Path, default=RIPGREP_ASSETS_DIR)
    parser.add_argument(
        "--version",
        default=(os.environ.get("RIPGREP_VERSION") or ""),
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
    target = dest_dir / exe_name()

    # 幂等跳过：每次 desktop:pack 都串本脚本，已有非空产物就不重复下载。
    # 判 st_size > 0 而不是 exists()：下载中断的 0 字节残留不能当作已就位。
    if not args.force and target.is_file() and target.stat().st_size > 0:
        print(f"ripgrep binary already present: {target}")
        return 0

    local = find_local_source(args.source)
    try:
        if local is not None:
            dest_dir.mkdir(parents=True, exist_ok=True)
            shutil.copy2(local, target)
            target.chmod(0o755)
            print(f"ripgrep binary ready (local): {target}")
            return 0
        version = _resolve_version(args.version, allow_unapproved=args.allow_unapproved)
        download_release(version, dest_dir)
        print(f"ripgrep binary ready (release {version}): {target}")
        return 0
    except (SystemExit, Exception) as exc:  # noqa: BLE001 — 构建脚本要把原因说清楚
        reason = str(exc) if isinstance(exc, SystemExit) else f"{type(exc).__name__}: {exc}"
        message = f"prepare ripgrep failed: {reason}"
        if args.optional:
            print(f"warning: {message}", file=sys.stderr)
            return 0
        print(message, file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
