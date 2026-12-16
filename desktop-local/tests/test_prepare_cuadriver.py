"""``desktop-local/scripts/prepare_cuadriver.py`` 的单元测试。

**为什么值得写**：cua-driver 的 release 资产没有逐资产 ``.sha256``，只有 release 级
``SHA256SUMS``；且包里混有不需要的 SDK DLL / Node runtime，全量解压会把几十 MB
无关文件塞进安装包。提取清单、`uia` 配套、校验和白名单任何一处退化，都只能在
元数据任何一处退化，都只能在用户启用内置 cua-driver 插件后暴露。所有用例**不联网**。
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


def _load_prepare_cuadriver():
    spec = importlib.util.spec_from_file_location("prepare_cuadriver", SCRIPTS_DIR / "prepare_cuadriver.py")
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    sys.modules["prepare_cuadriver"] = module
    spec.loader.exec_module(module)
    return module


prepare_cuadriver = _load_prepare_cuadriver()


def _pin(monkeypatch, system: str = "Windows", machine: str = "AMD64") -> None:
    monkeypatch.setattr(prepare_cuadriver.platform, "system", lambda: system)
    monkeypatch.setattr(prepare_cuadriver.platform, "machine", lambda: machine)
    for name in ("CUA_DRIVER_VERSION", "CUA_DRIVER_BIN"):
        monkeypatch.delenv(name, raising=False)


def _run(monkeypatch, *args):
    """以给定 CLI 参数调用 ``main()``（main 读 sys.argv，不接参数列表）。"""
    monkeypatch.setattr(sys, "argv", ["prepare_cuadriver.py", *args])
    return prepare_cuadriver.main()


def _forbid_download(monkeypatch) -> None:
    def _boom(*_args, **_kwargs):
        raise AssertionError("不该走到网络下载（本地源或跳过路径应已命中）")

    monkeypatch.setattr(prepare_cuadriver, "download_release", _boom)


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
    monkeypatch.setattr(prepare_cuadriver.platform, "system", lambda: system)
    monkeypatch.setattr(prepare_cuadriver.platform, "machine", lambda: machine)
    assert prepare_cuadriver.platform_key() == expected


def test_unsupported_platform_fails_loud(monkeypatch):
    monkeypatch.setattr(prepare_cuadriver.platform, "system", lambda: "Windows")
    monkeypatch.setattr(prepare_cuadriver.platform, "machine", lambda: "riscv64")
    with pytest.raises(SystemExit):
        prepare_cuadriver.platform_key()
    monkeypatch.setattr(prepare_cuadriver.platform, "system", lambda: "FreeBSD")
    monkeypatch.setattr(prepare_cuadriver.platform, "machine", lambda: "AMD64")
    with pytest.raises(SystemExit):
        prepare_cuadriver.platform_key()


@pytest.mark.parametrize(
    ("system", "machine", "asset_platform", "ext"),
    [
        ("Windows", "AMD64", "windows-x86_64", "zip"),
        ("Windows", "ARM64", "windows-arm64", "zip"),
        ("Darwin", "x86_64", "darwin-x86_64", "tar.gz"),
        ("Darwin", "arm64", "darwin-arm64", "tar.gz"),
        ("Linux", "x86_64", "linux-x86_64", "tar.gz"),
        ("Linux", "aarch64", "linux-arm64", "tar.gz"),
    ],
)
def test_release_asset_names_match_upstream(monkeypatch, system, machine, asset_platform, ext):
    monkeypatch.setattr(prepare_cuadriver.platform, "system", lambda: system)
    monkeypatch.setattr(prepare_cuadriver.platform, "machine", lambda: machine)
    assert prepare_cuadriver.release_asset() == (asset_platform, ext)


# ---------------------------------------------------------------- 校验和


def test_parse_checksum_picks_asset_and_fails_closed():
    digest = "d8a984cfad3207abab60fdf80e14b9aeefb81f7676d6f71941611efa264abf7c"
    text = (
        f"9c230aceef1a27315c631ff93f22dfabf74ba2c063a64df6306bf0d037d35c34  cua-driver-rs-0.73.7-linux-x86_64.tar.gz\n"
        f"{digest}  cua-driver-rs-0.73.7-windows-x86_64.zip\n"
    )
    assert prepare_cuadriver.parse_checksum(text, "cua-driver-rs-0.73.7-windows-x86_64.zip") == digest
    with pytest.raises(SystemExit):
        prepare_cuadriver.parse_checksum(text, "cua-driver-rs-0.73.7-windows-arm64.zip")
    with pytest.raises(SystemExit):
        prepare_cuadriver.parse_checksum("not-a-hash  cua-driver-rs-0.73.7-windows-x86_64.zip",
                                         "cua-driver-rs-0.73.7-windows-x86_64.zip")


# ---------------------------------------------------------------- 版本白名单


def test_resolve_version_fail_closed():
    assert prepare_cuadriver.DEFAULT_VERSION in prepare_cuadriver.ALLOWED_VERSIONS
    assert prepare_cuadriver._resolve_version("", allow_unapproved=False) == prepare_cuadriver.DEFAULT_VERSION
    assert prepare_cuadriver._resolve_version("v0.73.7", allow_unapproved=False) == "0.73.7"
    with pytest.raises(SystemExit):
        prepare_cuadriver._resolve_version("9.9.9", allow_unapproved=False)
    assert prepare_cuadriver._resolve_version("9.9.9", allow_unapproved=True) == "9.9.9"


# ---------------------------------------------------------------- 运行最小集


def _make_zip(path: Path, entries: dict[str, bytes], root: str = "cua-driver-rs-0.73.7-windows-x86_64") -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        for name, data in entries.items():
            zf.writestr(f"{root}/{name}" if root else name, data)
    path.write_bytes(buf.getvalue())
    return buf.getvalue()


def _release_entries(exe: str) -> dict[str, bytes]:
    return {
        f"cua-driver{exe}": b"MZ" + b"a" * 2048,
        f"cua-driver-uia{exe}": b"MZ" + b"b" * 2048,
        f"cua-cursor-theme{exe}": b"MZ" + b"c" * 2048,
        "cua_driver_sdk.dll": b"d" * 4096,
        "cua_driver_node_runtime.node": b"e" * 1024,
        "schemas.json": b"{}",
        "cua_driver_abi.h": b"// header",
        "LICENSE": b"MIT License",
        "THIRD_PARTY_NOTICES.md": b"notices",
    }


def test_extract_keeps_minimal_runtime_only(monkeypatch, tmp_path):
    _pin(monkeypatch)
    exe = prepare_cuadriver._exe_suffix()
    asset = tmp_path / "cua.zip"
    _make_zip(asset, _release_entries(exe))
    dest = tmp_path / "out"
    target = prepare_cuadriver._extract(asset, "zip", dest)
    assert target.name == f"cua-driver{exe}"
    assert sorted(p.name for p in dest.iterdir()) == sorted(
        [f"cua-driver{exe}", f"cua-driver-uia{exe}", f"cua-cursor-theme{exe}", "LICENSE", "THIRD_PARTY_NOTICES.md"]
    )


def test_extract_requires_uia_companion(monkeypatch, tmp_path):
    _pin(monkeypatch)
    exe = prepare_cuadriver._exe_suffix()
    asset = tmp_path / "cua.zip"
    entries = {f"cua-driver{exe}": b"MZ" + b"a" * 2048}
    _make_zip(asset, entries)
    with pytest.raises(SystemExit, match="cua-driver-uia"):
        prepare_cuadriver._extract(asset, "zip", tmp_path / "out")


def test_extract_rejects_path_traversal(monkeypatch, tmp_path):
    _pin(monkeypatch)
    bad = tmp_path / "bad.zip"
    with zipfile.ZipFile(bad, "w") as zf:
        zf.writestr("../evil.txt", b"x")
    with pytest.raises(SystemExit):
        prepare_cuadriver._extract(bad, "zip", tmp_path / "out")


def test_extract_handles_tar_gz(monkeypatch, tmp_path):
    _pin(monkeypatch, "Darwin", "arm64")
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        for name, data in _release_entries("").items():
            info = tarfile.TarInfo(f"cua-driver-rs-0.73.7-darwin-arm64/{name}")
            info.size = len(data)
            tf.addfile(info, io.BytesIO(data))
    asset = tmp_path / "cua.tar.gz"
    asset.write_bytes(buf.getvalue())
    dest = tmp_path / "out"
    prepare_cuadriver._extract(asset, "tar.gz", dest)
    assert sorted(p.name for p in dest.iterdir()) == sorted(
        ["cua-driver", "cua-driver-uia", "cua-cursor-theme", "LICENSE", "THIRD_PARTY_NOTICES.md"]
    )


def test_is_complete_requires_both_nonempty_binaries(monkeypatch, tmp_path):
    _pin(monkeypatch)
    exe = prepare_cuadriver._exe_suffix()
    dest = tmp_path / "out"
    dest.mkdir()
    (dest / f"cua-driver{exe}").write_bytes(b"MZ" + b"a" * 2048)
    assert prepare_cuadriver._is_complete(dest) is False
    (dest / f"cua-driver-uia{exe}").write_bytes(b"")
    assert prepare_cuadriver._is_complete(dest) is False
    (dest / f"cua-driver-uia{exe}").write_bytes(b"MZ" + b"b" * 2048)
    assert prepare_cuadriver._is_complete(dest) is True


# ---------------------------------------------------------------- 就位与幂等


def test_existing_complete_artifact_skips_download(monkeypatch, tmp_path, capsys):
    _pin(monkeypatch)
    _forbid_download(monkeypatch)
    monkeypatch.setattr(prepare_cuadriver, "find_local_source", lambda raw: None)
    dest = tmp_path / "win32-x64"
    dest.mkdir(parents=True)
    (dest / "cua-driver.exe").write_bytes(b"MZ" + b"a" * 2048)
    (dest / "cua-driver-uia.exe").write_bytes(b"MZ" + b"b" * 2048)
    assert _run(monkeypatch, "--dest", str(tmp_path)) == 0
    assert "already present" in capsys.readouterr().out


def test_local_source_directory_copies_runtime(monkeypatch, tmp_path):
    _pin(monkeypatch)
    _forbid_download(monkeypatch)
    src = tmp_path / "unzipped"
    src.mkdir()
    (src / "cua-driver.exe").write_bytes(b"MZ" + b"a" * 2048)
    (src / "cua-driver-uia.exe").write_bytes(b"MZ" + b"b" * 2048)
    (src / "cua-cursor-theme.exe").write_bytes(b"MZ" + b"c" * 2048)
    (src / "LICENSE").write_text("MIT License", encoding="utf-8")
    (src / "cua_driver_sdk.dll").write_bytes(b"d" * 4096)
    assets = tmp_path / "assets"
    assert _run(monkeypatch, "--source", str(src), "--dest", str(assets)) == 0
    out = assets / "win32-x64"
    assert (out / "cua-driver.exe").read_bytes().startswith(b"MZ")
    assert sorted(p.name for p in out.iterdir()) == sorted(
        ["cua-driver.exe", "cua-driver-uia.exe", "cua-cursor-theme.exe", "LICENSE"]
    )


def test_local_source_without_uia_fails(monkeypatch, tmp_path, capsys):
    _pin(monkeypatch)
    _forbid_download(monkeypatch)
    src = tmp_path / "only-main"
    src.mkdir()
    (src / "cua-driver.exe").write_bytes(b"MZ" + b"a" * 2048)
    assert _run(monkeypatch, "--source", str(src), "--dest", str(tmp_path / "assets")) == 1
    assert "cua-driver-uia" in capsys.readouterr().err


# ---------------------------------------------------------------- 下载与解压


def test_download_release_verifies_sha256sums_and_extracts(monkeypatch, tmp_path):
    _pin(monkeypatch)
    exe = prepare_cuadriver._exe_suffix()
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        for name, data in _release_entries(exe).items():
            zf.writestr(f"cua-driver-rs-0.73.7-windows-x86_64/{name}", data)
    blob = buf.getvalue()
    digest = hashlib.sha256(blob).hexdigest()
    asset_name = "cua-driver-rs-0.73.7-windows-x86_64.zip"

    def _download(url: str, dest: Path) -> None:
        dest.parent.mkdir(parents=True, exist_ok=True)
        if url.endswith("SHA256SUMS"):
            dest.write_text(f"{digest}  {asset_name}\n", encoding="utf-8")
        else:
            dest.write_bytes(blob)

    monkeypatch.setattr(prepare_cuadriver, "_download", _download)
    target = prepare_cuadriver.download_release("0.73.7", tmp_path / "out")
    assert target.is_file() and target.name == "cua-driver.exe"
    assert (tmp_path / "out" / "cua-driver-uia.exe").is_file()
    assert not (tmp_path / "out" / "cua_driver_sdk.dll").exists()


def test_download_release_rejects_bad_checksum(monkeypatch, tmp_path):
    _pin(monkeypatch)
    exe = prepare_cuadriver._exe_suffix()
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as zf:
        for name, data in _release_entries(exe).items():
            zf.writestr(f"cua-driver-rs-0.73.7-windows-x86_64/{name}", data)
    blob = buf.getvalue()
    asset_name = "cua-driver-rs-0.73.7-windows-x86_64.zip"

    def _download(url: str, dest: Path) -> None:
        if url.endswith("SHA256SUMS"):
            dest.write_text(f"{'0' * 64}  {asset_name}\n", encoding="utf-8")
        else:
            dest.write_bytes(blob)

    monkeypatch.setattr(prepare_cuadriver, "_download", _download)
    with pytest.raises(SystemExit, match="checksum mismatch"):
        prepare_cuadriver.download_release("0.73.7", tmp_path / "out")


def test_optional_swallows_failure_as_warning(monkeypatch, tmp_path, capsys):
    _pin(monkeypatch)
    monkeypatch.setattr(prepare_cuadriver, "find_local_source", lambda raw: None)

    def _boom(*_args, **_kwargs):
        raise SystemExit("no network")

    monkeypatch.setattr(prepare_cuadriver, "download_release", _boom)
    assert _run(monkeypatch, "--dest", str(tmp_path), "--optional") == 0
    assert "warning" in capsys.readouterr().err
    assert _run(monkeypatch, "--dest", str(tmp_path)) == 1
