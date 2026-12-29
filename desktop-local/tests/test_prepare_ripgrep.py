"""``desktop-local/scripts/prepare_ripgrep.py`` 的单元测试。

**为什么值得写**：安装包里缺 ripgrep 或放错平台，`RIPGREP_ENABLED` 一开就报错；
0 字节残留被当作"已就位"则只会在用户机器上暴露。所有用例**不联网**：下载路径
一律 monkeypatch，只验证校验、解压、白名单与幂等跳过逻辑。
"""

from __future__ import annotations

import hashlib
import importlib.util
import io
import sys
import tarfile
import zipfile
from pathlib import Path

import pytest

SCRIPTS_DIR = Path(__file__).resolve().parents[1] / "scripts"


def _load_prepare_ripgrep():
    spec = importlib.util.spec_from_file_location("prepare_ripgrep", SCRIPTS_DIR / "prepare_ripgrep.py")
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    sys.modules["prepare_ripgrep"] = module
    spec.loader.exec_module(module)
    return module


prepare_ripgrep = _load_prepare_ripgrep()


def _pin(monkeypatch, system: str = "Windows", machine: str = "AMD64") -> None:
    monkeypatch.setattr(prepare_ripgrep.platform, "system", lambda: system)
    monkeypatch.setattr(prepare_ripgrep.platform, "machine", lambda: machine)
    for name in ("RIPGREP_VERSION", "RIPGREP_BIN"):
        monkeypatch.delenv(name, raising=False)


def _run(monkeypatch, *args):
    """以给定 CLI 参数调用 ``main()``（main 读 sys.argv，不接参数列表）。"""
    monkeypatch.setattr(sys, "argv", ["prepare_ripgrep.py", *args])
    return prepare_ripgrep.main()


def _forbid_download(monkeypatch) -> None:
    def _boom(*_args, **_kwargs):
        raise AssertionError("不该走到网络下载（本地源或跳过路径应已命中）")

    monkeypatch.setattr(prepare_ripgrep, "download_release", _boom)


# ---------------------------------------------------------------- 平台键


@pytest.mark.parametrize(
    ("system", "machine", "expected"),
    [
        ("Windows", "AMD64", "win32-x64"),
        ("Windows", "ARM64", "win32-arm64"),
        ("Darwin", "arm64", "darwin-arm64"),
        ("Darwin", "x86_64", "darwin-x64"),
        ("Linux", "x86_64", "linux-x64"),
        ("Linux", "aarch64", "linux-arm64"),
    ],
)
def test_platform_key_covers_every_release_target(monkeypatch, system, machine, expected):
    monkeypatch.setattr(prepare_ripgrep.platform, "system", lambda: system)
    monkeypatch.setattr(prepare_ripgrep.platform, "machine", lambda: machine)
    assert prepare_ripgrep.platform_key() == expected


def test_unsupported_platform_fails_loud(monkeypatch):
    monkeypatch.setattr(prepare_ripgrep.platform, "system", lambda: "Windows")
    monkeypatch.setattr(prepare_ripgrep.platform, "machine", lambda: "riscv64")
    with pytest.raises(SystemExit):
        prepare_ripgrep.platform_key()
    monkeypatch.setattr(prepare_ripgrep.platform, "system", lambda: "FreeBSD")
    monkeypatch.setattr(prepare_ripgrep.platform, "machine", lambda: "AMD64")
    with pytest.raises(SystemExit):
        prepare_ripgrep.platform_key()


@pytest.mark.parametrize(
    ("system", "machine", "triple", "ext", "name"),
    [
        ("Windows", "AMD64", "x86_64-pc-windows-msvc", "zip", "rg.exe"),
        ("Windows", "ARM64", "aarch64-pc-windows-msvc", "zip", "rg.exe"),
        ("Darwin", "x86_64", "x86_64-apple-darwin", "tar.gz", "rg"),
        ("Darwin", "arm64", "aarch64-apple-darwin", "tar.gz", "rg"),
        ("Linux", "x86_64", "x86_64-unknown-linux-musl", "tar.gz", "rg"),
        ("Linux", "aarch64", "aarch64-unknown-linux-musl", "tar.gz", "rg"),
    ],
)
def test_target_triple_matches_upstream_asset_naming(monkeypatch, system, machine, triple, ext, name):
    monkeypatch.setattr(prepare_ripgrep.platform, "system", lambda: system)
    monkeypatch.setattr(prepare_ripgrep.platform, "machine", lambda: machine)
    assert prepare_ripgrep.target_triple() == (triple, ext, name)


# ---------------------------------------------------------------- 校验和


def test_parse_sha256_accepts_certutil_and_sha256sum_formats():
    digest = "f418ae83e63046a94a7b5f3a44bf3a169f66e689164856ecee02547131c73931"
    certutil = f"SHA256 hash of ripgrep-16.0.0-x86_64-pc-windows-msvc.zip:\r\n{digest}\r\nCertUtil: -hashfile command completed successfully.\r\n"
    sha256sum = f"{digest}  ripgrep-16.0.0-x86_64-pc-windows-msvc.zip\n"
    assert prepare_ripgrep._parse_sha256(certutil) == digest
    assert prepare_ripgrep._parse_sha256(sha256sum) == digest
    with pytest.raises(SystemExit):
        prepare_ripgrep._parse_sha256("no digest here")


# ---------------------------------------------------------------- 版本白名单


def test_resolve_version_fail_closed():
    assert prepare_ripgrep.DEFAULT_VERSION in prepare_ripgrep.ALLOWED_VERSIONS
    assert prepare_ripgrep._resolve_version("", allow_unapproved=False) == prepare_ripgrep.DEFAULT_VERSION
    assert prepare_ripgrep._resolve_version("v16.0.0", allow_unapproved=False) == "16.0.0"
    with pytest.raises(SystemExit):
        prepare_ripgrep._resolve_version("99.0.0", allow_unapproved=False)
    assert prepare_ripgrep._resolve_version("99.0.0", allow_unapproved=True) == "99.0.0"


# ---------------------------------------------------------------- 就位与幂等


def test_existing_nonempty_artifact_skips_download(monkeypatch, tmp_path, capsys):
    _pin(monkeypatch)
    _forbid_download(monkeypatch)
    monkeypatch.setattr(prepare_ripgrep, "find_local_source", lambda raw: None)
    target = tmp_path / "win32-x64" / "rg.exe"
    target.parent.mkdir(parents=True)
    target.write_bytes(b"MZ" + b"\0" * 4096)
    assert _run(monkeypatch, "--dest", str(tmp_path)) == 0
    assert "already present" in capsys.readouterr().out


def test_zero_byte_artifact_is_not_trusted(monkeypatch, tmp_path):
    _pin(monkeypatch)
    target = tmp_path / "win32-x64" / "rg.exe"
    target.parent.mkdir(parents=True)
    target.write_bytes(b"")
    called = {}

    def _fake_download(version, dest_dir):
        called["version"] = version
        dest_dir.mkdir(parents=True, exist_ok=True)
        (dest_dir / "rg.exe").write_bytes(b"MZ" + b"\0" * 4096)
        return dest_dir / "rg.exe"

    monkeypatch.setattr(prepare_ripgrep, "find_local_source", lambda raw: None)
    monkeypatch.setattr(prepare_ripgrep, "download_release", _fake_download)
    assert _run(monkeypatch, "--dest", str(tmp_path)) == 0
    assert called["version"] == prepare_ripgrep.DEFAULT_VERSION
    assert target.stat().st_size > 0


def test_local_source_copies_without_network(monkeypatch, tmp_path):
    _pin(monkeypatch)
    _forbid_download(monkeypatch)
    src = tmp_path / "downloaded" / "rg.exe"
    src.parent.mkdir()
    src.write_bytes(b"MZ" + b"x" * 4096)
    dest = tmp_path / "assets"
    assert _run(monkeypatch, "--source", str(src), "--dest", str(dest)) == 0
    out = dest / "win32-x64" / "rg.exe"
    assert out.read_bytes() == src.read_bytes()


# ---------------------------------------------------------------- 下载与解压


def _fake_download_zip(
        tmp_path: Path,
        monkeypatch,
        *,
        triple: str,
        body: bytes = b"MZ" + b"z" * 2048,
        urls: list[str] | None = None,
):
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        zf.writestr(f"ripgrep-16.0.0-{triple}/rg.exe", body)
    blob = buf.getvalue()
    digest = hashlib.sha256(blob).hexdigest()

    def _download(url: str, dest: Path) -> None:
        if urls is not None:
            urls.append(url)
        dest.parent.mkdir(parents=True, exist_ok=True)
        if url.endswith(".sha256"):
            dest.write_text(f"SHA256 hash of x.zip:\r\n{digest}\r\n", encoding="utf-8")
        else:
            dest.write_bytes(blob)

    monkeypatch.setattr(prepare_ripgrep, "_download", _download)
    return blob, digest


def test_download_release_verifies_checksum_and_extracts(monkeypatch, tmp_path):
    _pin(monkeypatch)
    triple, _ext, _name = prepare_ripgrep.target_triple()
    _fake_download_zip(tmp_path, monkeypatch, triple=triple)
    target = prepare_ripgrep.download_release("16.0.0", tmp_path / "out")
    assert target.is_file() and target.name == "rg.exe"
    assert target.read_bytes().startswith(b"MZ")


def test_download_release_uses_unprefixed_tag(monkeypatch, tmp_path):
    """ripgrep 的 release tag 是 16.0.0（无 v 前缀），带 v 会 404。"""
    _pin(monkeypatch)
    triple, _ext, _name = prepare_ripgrep.target_triple()
    urls: list[str] = []
    _fake_download_zip(tmp_path, monkeypatch, triple=triple, urls=urls)
    prepare_ripgrep.download_release("16.0.0", tmp_path / "out")
    assert urls and all("/download/16.0.0/" in url for url in urls)
    assert all("/download/v16.0.0/" not in url for url in urls)


def test_download_release_rejects_bad_checksum(monkeypatch, tmp_path):
    _pin(monkeypatch)
    triple, _ext, _name = prepare_ripgrep.target_triple()

    def _download(url: str, dest: Path) -> None:
        if url.endswith(".sha256"):
            dest.write_text("0" * 64, encoding="utf-8")
        else:
            buf = io.BytesIO()
            with zipfile.ZipFile(buf, "w") as zf:
                zf.writestr(f"ripgrep-16.0.0-{triple}/rg.exe", b"MZ")
            dest.write_bytes(buf.getvalue())

    monkeypatch.setattr(prepare_ripgrep, "_download", _download)
    with pytest.raises(SystemExit, match="checksum mismatch"):
        prepare_ripgrep.download_release("16.0.0", tmp_path / "out")


def test_extract_rejects_path_traversal(tmp_path):
    bad = tmp_path / "bad.zip"
    with zipfile.ZipFile(bad, "w") as zf:
        zf.writestr("../evil.txt", b"x")
    with pytest.raises(SystemExit):
        prepare_ripgrep._extract(bad, "zip", "rg.exe", tmp_path / "out")


def test_extract_handles_tar_gz(tmp_path):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        info = tarfile.TarInfo("ripgrep-16.0.0-aarch64-apple-darwin/rg")
        payload = b"not-a-real-binary" * 100
        info.size = len(payload)
        tf.addfile(info, io.BytesIO(payload))
    asset = tmp_path / "rg.tar.gz"
    asset.write_bytes(buf.getvalue())
    target = prepare_ripgrep._extract(asset, "tar.gz", "rg", tmp_path / "out")
    assert target.read_bytes() == payload


# ---------------------------------------------------------------- --optional


def test_optional_swallows_failure_as_warning(monkeypatch, tmp_path, capsys):
    _pin(monkeypatch)
    monkeypatch.setattr(prepare_ripgrep, "find_local_source", lambda raw: None)

    def _boom(*_args, **_kwargs):
        raise SystemExit("no network")

    monkeypatch.setattr(prepare_ripgrep, "download_release", _boom)
    assert _run(monkeypatch, "--dest", str(tmp_path), "--optional") == 0
    assert "warning" in capsys.readouterr().err
    assert _run(monkeypatch, "--dest", str(tmp_path)) == 1
