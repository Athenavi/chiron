#!/usr/bin/env python
"""同机回环 HTTP 压测采集（仅标准库）—— 为 PRD 4.2 的网关吞吐/延迟指标采数。

对应 PRD（docs/prd-gpui-kit-rewrite.md）4.2「网关」两行：单机回环 `GET /healthz`
吞吐与延迟（`gateway_rps`、`gateway_p99_ms`）。同机回环，不出网。

用法：

    python scripts/perf/bench_http.py --base-url http://127.0.0.1:8000 --path /healthz \
        --duration 10 --concurrency 32 --output reports/perf-new-2026-12-30.json

与 `scripts/perf/Measure-Gateway.ps1` 输出同一组字段（`implementation` 字段区分
实现）。两者取舍见 `scripts/perf/Readme.md`：本脚本在任何装了 Python 3.11+ 的
机器（CI、Linux、Windows）都能跑，是首选；PS 版只在「只有 PowerShell」的采集机上用。

口径（与 PS 版严格一致，改动必须两边同改）：

* 每个 worker 线程持有一条 HTTP/1.1 keep-alive 连接，循环发请求直到全局 deadline；
* 延迟 = 单请求 `time.perf_counter()` 往返（含读完整响应体），单位毫秒；
* 前 `--warmup` 秒的请求计入 success/error 计数，但延迟样本不进分位数；
* `rps = success_count / elapsed_seconds`（elapsed 为实测墙钟时长，含 warmup，
  因此开了 warmup 时该值偏保守）；
* 分位数用 nearest-rank：对已升序的 n 个样本，`idx = ceil(p/100 * n) - 1`，
  夹到 `[0, n-1]`。两个实现必须用同一个公式，否则旧版/新版对比不成立。

退出码：0 = 正常采到样本；1 = 错误率超过 `--max-error-rate`；2 = 参数错误或
一个请求都没发出去（网关没起来）。

诚实边界：Python 线程有 GIL，`perf_counter` 与 `getresponse` 之间会有调度抖动，
延迟 P99 在极高吞吐（>20k RPS）下会被本机压测端抬高；要贴近 50k RPS 的目标值，
建议改用 `oha`/`wrk` 交叉验证（见 Readme.md「已知局限」）。
"""

from __future__ import annotations

import argparse
import contextlib
import http.client
import json
import math
import pathlib
import platform
import socket
import sys
import threading
import time
import urllib.parse
from datetime import UTC, datetime
from typing import Any

USER_AGENT = "chiron-perf-bench-http/1"
REQUEST_HEADERS = {
    "Connection": "keep-alive",
    "User-Agent": USER_AGENT,
    "Accept": "*/*",
}

HONEST_NOTES = [
    "Latency is measured client-side with time.perf_counter around one keep-alive round trip.",
    "Percentiles use nearest-rank on the merged sample set of all workers.",
    "Warmup requests are counted in success/error totals but excluded from latency samples.",
    "rps = success_count / elapsed_seconds where elapsed includes the warmup window.",
    "Upstream LLM/API latency is never part of this loopback measurement (PRD 4.5).",
]


def parse_target(base_url: str, path: str) -> tuple[str, str, int, str]:
    """把 --base-url 与 --path 合成 (scheme, host, port, request_target)。"""
    parts = urllib.parse.urlsplit(base_url)
    if parts.scheme not in ("http", "https"):
        raise ValueError(f"--base-url must start with http:// or https://, got: {base_url!r}")
    if not parts.hostname:
        raise ValueError(f"--base-url has no host component: {base_url!r}")
    port = parts.port or (443 if parts.scheme == "https" else 80)
    prefix = parts.path.rstrip("/")
    target = prefix + (path if path.startswith("/") else "/" + path)
    return parts.scheme, parts.hostname, port, target


def open_connection(scheme: str, host: str, port: int, timeout: float) -> http.client.HTTPConnection:
    """建一条连接；https 走 HTTPSConnection，其余走 HTTPConnection。"""
    if scheme == "https":
        return http.client.HTTPSConnection(host, port, timeout=timeout)
    return http.client.HTTPConnection(host, port, timeout=timeout)


def percentile_of_sorted(ordered: list[float], percent: float) -> float:
    """nearest-rank 分位数；`ordered` 必须已升序（两个实现共用同一公式）。"""
    if not ordered:
        return 0.0
    idx = math.ceil(percent / 100.0 * len(ordered)) - 1
    idx = max(0, min(len(ordered) - 1, idx))
    return ordered[idx]


def worker_loop(
    scheme: str,
    host: str,
    port: int,
    target: str,
    method: str,
    timeout: float,
    deadline: float,
    warmup_end: float,
) -> tuple[int, int, list[float]]:
    """一个并发槽：keep-alive 循环发请求，返回 (成功数, 错误数, 延迟样本 ms)。"""
    ok = 0
    errors = 0
    latencies: list[float] = []
    conn: http.client.HTTPConnection | None = None
    try:
        while time.perf_counter() < deadline:
            if conn is None:
                conn = open_connection(scheme, host, port, timeout)
            started = time.perf_counter()
            try:
                conn.request(method, target, headers=REQUEST_HEADERS)
                response = conn.getresponse()
                response.read()
                elapsed_ms = (time.perf_counter() - started) * 1000.0
                if 200 <= response.status < 300:
                    ok += 1
                else:
                    errors += 1
                if response.will_close:
                    conn.close()
                    conn = None
                if started >= warmup_end:
                    latencies.append(elapsed_ms)
            except (OSError, http.client.HTTPException):
                errors += 1
                if conn is not None:
                    with contextlib.suppress(OSError):
                        conn.close()
                    conn = None
                # 目标端口没起来时，避免把所有 CPU 烧在重连上
                time.sleep(0.001)
    finally:
        if conn is not None:
            with contextlib.suppress(OSError):
                conn.close()
    return ok, errors, latencies


def run_benchmark(args: argparse.Namespace) -> dict[str, Any]:
    """跑完整一轮压测，返回可直接序列化的报告 dict。"""
    scheme, host, port, target = parse_target(args.base_url, args.path)
    concurrency = max(1, int(args.concurrency))
    duration = max(0.1, float(args.duration))
    warmup = max(0.0, float(args.warmup))
    method = args.method.upper()

    start = time.perf_counter()
    warmup_end = start + warmup
    deadline = warmup_end + duration

    slots: list[tuple[int, int, list[float]] | None] = [None] * concurrency

    def runner(index: int) -> None:
        slots[index] = worker_loop(
            scheme, host, port, target, method, float(args.timeout), deadline, warmup_end
        )

    threads: list[threading.Thread] = []
    for index in range(concurrency):
        thread = threading.Thread(target=runner, args=(index,), name=f"bench-http-{index}", daemon=True)
        thread.start()
        threads.append(thread)
    for thread in threads:
        thread.join()

    elapsed = max(time.perf_counter() - start, 1e-9)
    done = [slot for slot in slots if slot is not None]
    ok_total = sum(slot[0] for slot in done)
    error_total = sum(slot[1] for slot in done)
    samples = sorted(ms for slot in done for ms in slot[2])
    total = ok_total + error_total

    latency = {
        "samples": len(samples),
        "p50": round(percentile_of_sorted(samples, 50), 3),
        "p95": round(percentile_of_sorted(samples, 95), 3),
        "p99": round(percentile_of_sorted(samples, 99), 3),
        "max": round(samples[-1], 3) if samples else 0.0,
        "mean": round(sum(samples) / len(samples), 3) if samples else 0.0,
    }

    return {
        "tool": "scripts/perf/bench_http.py",
        "implementation": "python-stdlib",
        "schema_version": 1,
        "label": args.label,
        "generated_at": datetime.now(UTC).astimezone().isoformat(timespec="seconds"),
        "host": socket.gethostname(),
        "os": platform.platform(),
        "python_version": platform.python_version(),
        "base_url": args.base_url,
        "path": args.path,
        "method": method,
        "concurrency": concurrency,
        "duration_seconds": duration,
        "warmup_seconds": warmup,
        "timeout_seconds": float(args.timeout),
        "elapsed_seconds": round(elapsed, 3),
        "requests_total": total,
        "success_count": ok_total,
        "error_count": error_total,
        "error_rate": round(error_total / total, 6) if total else 0.0,
        "rps": round(ok_total / elapsed, 1),
        "latency_ms": latency,
        "notes": HONEST_NOTES,
    }


def write_json(path: pathlib.Path, payload: dict[str, Any]) -> None:
    """写 UTF-8 无 BOM 的 JSON（reports/ 里已有 --json 直接用）。"""
    if str(path.parent) not in ("", "."):
        path.parent.mkdir(parents=True, exist_ok=True)
    text = json.dumps(payload, ensure_ascii=False, indent=2) + "\n"
    with open(path, "w", encoding="utf-8", newline="\n") as handle:
        handle.write(text)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="bench_http.py",
        description="Loopback HTTP benchmark for Chiron gateway throughput/latency (stdlib only).",
        epilog="Exit codes: 0 ok, 1 error rate above --max-error-rate, 2 bad arguments or no request sent.",
    )
    parser.add_argument("--base-url", default="http://127.0.0.1:8000", help="target origin, e.g. http://127.0.0.1:8000")
    parser.add_argument("--path", default="/healthz", help="request path appended to the origin (default /healthz)")
    parser.add_argument("--method", default="GET", help="HTTP method (default GET)")
    parser.add_argument("--duration", type=float, default=10.0, help="measurement window in seconds (default 10)")
    parser.add_argument("--concurrency", type=int, default=32, help="number of concurrent keep-alive workers (default 32)")
    parser.add_argument("--timeout", type=float, default=5.0, help="per-request socket timeout in seconds (default 5)")
    parser.add_argument("--warmup", type=float, default=0.0, help="warmup seconds excluded from latency samples (default 0)")
    parser.add_argument("--label", choices=("old", "new"), default="new", help="which build is being measured (old/new)")
    parser.add_argument("--output", default="reports/perf-gateway.json", help="path of the JSON result file")
    parser.add_argument(
        "--max-error-rate",
        type=float,
        default=0.01,
        help="exit 1 when error_count / requests_total exceeds this (default 0.01)",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.concurrency < 1:
        parser.error("--concurrency must be >= 1")
    if args.duration <= 0:
        parser.error("--duration must be > 0")
    if args.warmup < 0:
        parser.error("--warmup must be >= 0")
    if args.timeout <= 0:
        parser.error("--timeout must be > 0")

    try:
        report = run_benchmark(args)
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        print("ERROR: interrupted", file=sys.stderr)
        return 2

    write_json(pathlib.Path(args.output), report)

    print(
        f"requests={report['requests_total']} ok={report['success_count']} err={report['error_count']} "
        f"rps={report['rps']} p50={report['latency_ms']['p50']}ms p95={report['latency_ms']['p95']}ms "
        f"p99={report['latency_ms']['p99']}ms elapsed={report['elapsed_seconds']}s -> {args.output}"
    )

    if report["success_count"] == 0:
        print(
            f"ERROR: no successful request - is the gateway running at {args.base_url}?",
            file=sys.stderr,
        )
        return 2
    if report["error_rate"] > args.max_error_rate:
        print(
            f"ERROR: error rate {report['error_rate']} is above --max-error-rate {args.max_error_rate}",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
