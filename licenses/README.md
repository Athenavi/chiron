# License texts and overrides

`licenses/*.txt` 大多为 `THIRD_PARTY_NOTICES.md` 引用的标准许可证全文（SPDX 文本）。

以下文件不是 SPDX 模板，而是上游包内文件的逐字副本：

- `licenses/pe-sign-MIT.txt`（`pe-sign` 0.1.10 的 MIT 原文，含
  `Copyright (c) 2024 REinject`）；
- `licenses/NSIS-COPYING.txt`（NSIS 3.13 的 `COPYING`，包含 zlib/libpng、bzip2、
  CPL-1.0 与 LZMA 特别例外）；
- `licenses/cua-driver-MIT.txt`（cua-driver 0.73.7 的 `LICENSE.md`，含
  `Copyright (c) 2025 Cua AI, Inc.`），即 `resources/cua-driver/LICENSE.md`；
- `licenses/cua-driver-node-runtime-NOTICE.md`（`cua_driver_node_runtime.node`
  使用的 N-API 运行时 MPL-2.0 NOTICE，**不是**许可证全文；MPL-2.0 全文见
  `licenses/MPL-2.0.txt`），即
  `resources/cua-driver/upstream/node-runtime-NOTICE.md`。

升级对应组件时需要重新核对并替换这些文件。`scripts/stage-windows-release.ps1`
和发布 workflow 会校验两个 `cua-driver-*` 副本与 `resources/cua-driver/` 中
对应原文逐字节一致。

`licenses/overrides.json` 只登记**已人工核对上游 LICENSE** 的依赖，用于补充
`scripts/check_licenses.py` 在缺少本地 evidence（`tmp/go-licenses.txt` /
`tmp/python-licenses.json`）时的判定：

| 条目 | 许可证 | 依据 |
|---|---|---|
| `github.com/kr/pretty` | MIT | go.mod 间接依赖；上游 `LICENSE` 为 MIT，但 `go-licenses` 未把它列为可链接包 |
| `playwright` | Apache-2.0 | PyPI metadata / 上游 LICENSE |
| `uiautomation` | Apache-2.0 | PyPI metadata / 上游 LICENSE |

新增 override 时必须写明来源与核对日期，并在 `THIRD_PARTY_NOTICES.md` 保持同名条目；
不要把 SKIP 静默改成 OK。
