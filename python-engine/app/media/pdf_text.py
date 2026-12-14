"""PDF 文本 / 页数 / 文档元数据的唯一入口。

为什么不用 PyMuPDF：它以 AGPL-3.0（或 Artifex 商业许可）发布，与本项目的 MIT
目标冲突。这里只用到文本提取、页数与文档元数据，不需要渲染，因此换成 pypdf
（BSD-3-Clause）。

调用方不要再直接 import pypdf：解析失败的口径由调用方决定（预览返回空文本 +
可读提示，附件提取返回空串），适配层只负责把 pypdf 的异常原样抛出去。
"""

from __future__ import annotations

import io
from typing import Any


def _reader(data: bytes) -> Any:
    """打开 PDF；空口令加密的文件先尝试解密，失败交给后续读取报错。"""
    from pypdf import PdfReader

    reader = PdfReader(io.BytesIO(data), strict=False)
    if getattr(reader, "is_encrypted", False):
        try:
            reader.decrypt("")
        except Exception:  # noqa: BLE001 — 解密失败不是这里要翻译的错误
            pass
    return reader


def extract_text(data: bytes, *, max_chars: int | None = None) -> str:
    """按页顺序提取文本；``max_chars`` 非空时只读到够用为止并截断。"""
    reader = _reader(data)
    chunks: list[str] = []
    total = 0
    for page in reader.pages:
        piece = page.extract_text() or ""
        if piece:
            chunks.append(piece)
            total += len(piece)
        if max_chars is not None and total >= max_chars:
            break
    text = "\n".join(chunks)
    return text[:max_chars] if max_chars is not None else text


def page_count(data: bytes) -> int:
    return len(_reader(data).pages)


def metadata(data: bytes) -> dict[str, str]:
    """文档信息字典（``/Title``、``/Author`` 等）；读不到时返回空字典。"""
    raw = _reader(data).metadata
    if not raw:
        return {}
    return {str(key): str(value) for key, value in raw.items() if value is not None}
