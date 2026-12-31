# Third-party notices

Chiron itself is released under the MIT License (see `LICENSE`). This file lists the
third-party components that are distributed with it and the licenses they carry.

Keep this file in sync with `rust/Cargo.lock`, `go.mod`,
`python-engine/requirements.txt`, `pageindex-service/requirements.txt` and
`desktop-local/pyproject.toml` when those lists change. The authoritative license
text for each component is the one shipped with that component; the links below
point at the upstream projects.

## Rust workspace (GPUI)

Crates under `rust/` are MIT, matching the root `LICENSE`. Third-party Rust crates
are recorded in `rust/Cargo.lock`; the UI-facing dependencies distributed in the
desktop and wasm builds are:

| Component | Version | License | Notes |
| --- | --- | --- | --- |
| `gpui-kit` | 1.2.0 | Apache-2.0 | Pinned runtime/UI toolkit; includes `gpui`, `gpui-base`, `gpui-component`, `gpui-platform` and renderer crates |
| `gpui-kit-assets` | 1.2.0 | Apache-2.0 | Embeds Lucide 1.43.0 icons (ISC; Feather-derived icons under MIT); upstream attribution in the crate's `LICENSE-LUCIDE` |
| `gpui_platform_web` | 0.3.0 (vendored patch) | Apache-2.0 | Browser platform backend for GPUI, from crates.io (`531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`), vendored at `rust/vendor/gpui_platform_web/` under `[patch.crates-io]` to fix the IME-mirror input diff. License texts in the crate (`LICENSE-APACHE`, `LICENSE`); provenance and local changes in `PATCHES.md`. |
| IBM Plex Sans Regular/SemiBold | static TTF | SIL OFL 1.1 | Shipped in `rust/crates/chiron-web/assets/fonts/`; full license text in `rust/crates/chiron-web/assets/fonts/OFL.txt` |

### Windows production release additions (`chiron-update`, `chiron-server`)

`chiron-update` and `chiron-server` are MIT workspace crates. The Windows release
links the following crates that this production-release work added to
`rust/Cargo.lock` for the signed update path. License expressions and authors were
read from each published crate's `Cargo.toml`, and the declared license files were
read from the local Cargo registry source cache (nothing was downloaded from the
network):

| Component | Version | License (SPDX) | Authors / source |
| --- | --- | --- | --- |
| `asn1-rs` | 0.7.2 | MIT OR Apache-2.0 | Pierre Chifflier — https://github.com/rusticata/asn1-rs |
| `asn1-rs-derive` | 0.6.0 | MIT OR Apache-2.0 | Pierre Chifflier — https://github.com/rusticata/asn1-rs |
| `asn1-rs-impl` | 0.2.0 | MIT OR Apache-2.0 (`MIT/Apache-2.0` in manifest) | Pierre Chifflier — https://github.com/rusticata/asn1-rs |
| `chrono` | 0.4.46 | MIT OR Apache-2.0 | Kang Seonghoon and contributors — https://github.com/chronotope/chrono |
| `cms` | 0.2.3 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/formats/tree/master/cms |
| `const-oid` | 0.9.6 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/formats/tree/master/const-oid |
| `data-encoding` | 2.12.0 | MIT | Julien Cretin; Google Inc. (copyright notice) — https://github.com/ia0/data-encoding |
| `der` | 0.7.10 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/formats/tree/master/der |
| `der_derive` | 0.7.3 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/formats/tree/master/der/derive |
| `der-parser` | 10.0.0 | MIT OR Apache-2.0 | Pierre Chifflier — https://github.com/rusticata/der-parser |
| `flagset` | 0.4.7 | Apache-2.0 | Nathaniel McCallum — https://github.com/enarx/flagset |
| `iana-time-zone` | 0.1.65 | MIT OR Apache-2.0 | Andrew Straw, René Kijewski, Ryan Lopopolo — https://github.com/strawlab/iana-time-zone |
| `iana-time-zone-haiku` | 0.1.2 | MIT OR Apache-2.0 | René Kijewski — https://github.com/strawlab/iana-time-zone |
| `minimal-lexical` | 0.2.1 | MIT OR Apache-2.0 (`MIT/Apache-2.0` in manifest) | Alex Huszagh — https://github.com/Alexhuszagh/minimal-lexical |
| `nom` | 7.1.3 | MIT | Geoffroy Couprie — https://github.com/Geal/nom |
| `num-bigint-dig` | 0.8.6 | MIT OR Apache-2.0 (`MIT/Apache-2.0` in manifest) | dignifiedquire, The Rust Project Developers — https://github.com/dignifiedquire/num-bigint |
| `oid-registry` | 0.8.1 | MIT OR Apache-2.0 | Pierre Chifflier — https://github.com/rusticata/oid-registry |
| `pe-sign` | 0.1.10 | MIT (`license-file = "LICENSE"`; Copyright (c) 2024 REinject) | REinject — https://github.com/0xlane/pe-sign |
| `pem-rfc7468` | 0.7.0 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/formats/tree/master/pem-rfc7468 |
| `pem-rfc7468` | 1.0.0 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/formats |
| `pkcs1` | 0.7.5 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/formats/tree/master/pkcs1 |
| `pkcs8` | 0.10.2 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/formats/tree/master/pkcs8 |
| `rsa` | 0.9.10 | MIT OR Apache-2.0 | RustCrypto Developers, dignifiedquire — https://github.com/RustCrypto/RSA |
| `rusticata-macros` | 4.1.0 | MIT OR Apache-2.0 (`MIT/Apache-2.0` in manifest) | Pierre Chifflier — https://github.com/rusticata/rusticata-macros |
| `sha1` | 0.10.7 | MIT OR Apache-2.0 | RustCrypto Developers — https://github.com/RustCrypto/hashes |
| `sha2` | 0.10.9 | MIT OR Apache-2.0 | RustCrypto Developers — https://github.com/RustCrypto/hashes |
| `signature` | 2.2.0 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/traits/tree/master/signature |
| `spki` | 0.7.3 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/formats/tree/master/spki |
| `synstructure` | 0.13.2 | MIT | Nika Layzell — https://github.com/mystor/synstructure |
| `time-macros` | 0.2.32 | MIT OR Apache-2.0 | Jacob Pratt, Time contributors — https://github.com/time-rs/time |
| `tls_codec` | 0.4.2 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/formats |
| `tls_codec_derive` | 0.4.2 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/formats |
| `x509-cert` | 0.2.5 | Apache-2.0 OR MIT | RustCrypto Developers — https://github.com/RustCrypto/formats/tree/master/x509-cert |
| `x509-parser` | 0.18.1 | MIT OR Apache-2.0 | Pierre Chifflier — https://github.com/rusticata/x509-parser |

Notes:

- Versions above are the packages added by this work. Where `rust/Cargo.lock` also
  contains another version of the same crate (`const-oid` 0.10.3, `nom` 8.0.0,
  `num-bigint-dig` 0.9.1, `sha2` 0.11.3, `synstructure` 0.14.0), that version was
  already present and declares the same license expression.
- `cms` 0.2.3 and `asn1-rs-impl` 0.2.0 do not carry a `LICENSE*` file in their
  published crate archives; the expressions above come from their Cargo metadata.
  Confirm the upstream repository's license file before a public release.
- `pe-sign` declares no SPDX expression, only `license-file = "LICENSE"`. The
  verbatim MIT text (Copyright (c) 2024 REinject) is kept at
  `licenses/pe-sign-MIT.txt`; its README also states MIT. License scanners that
  read only the `license` field need an explicit review/exception for this crate.
- None of the crate archives above contains a `NOTICE` file.

Crates that were already in `rust/Cargo.lock` before this work but are newly used
directly by the release crates:

| Component | Version | License (SPDX) | Authors / source |
| --- | --- | --- | --- |
| `tracing-subscriber` | 0.3.24 | MIT | Eliza Weisman, David Barsky, Tokio Contributors — https://github.com/tokio-rs/tracing |
| `windows-sys` | 0.61.2 | MIT OR Apache-2.0 | Microsoft Corporation (Copyright (c) Microsoft Corporation) — https://github.com/microsoft/windows-rs |
| `embed-resource` | 3.0.12 | MIT | nabijaczleweli and contributors — https://github.com/nabijaczleweli/rust-embed-resource (build-time only; not linked into the shipped binaries) |
| `zstd` | 0.14.6 | BSD-3-Clause | gyscos and contributors — https://github.com/gyscos/zstd-rs |
| `zstd-safe` | 8.5.0 | BSD-3-Clause | gyscos and contributors — https://github.com/gyscos/zstd-rs |
| `zstd-sys` | 2.2.1+zstd.1.6.0 | BSD-3-Clause AND BSD-2-Clause | gyscos and contributors — https://github.com/gyscos/zstd-rs |

All other direct dependencies of the two new crates were already present in
`rust/Cargo.lock` and are not new third-party packages. This section documents the
new packages and the license files for them; it is not yet a complete per-crate
inventory of every pre-existing crate in the workspace lockfile. Before a public
release, run `cargo deny` (licenses and advisories) and `cargo about`/equivalent
over the whole `rust/Cargo.lock`, ship the resulting license texts, and fold any
findings into this section.

## Go modules

The Go build statically links these modules. All are MIT / BSD / Apache-2.0; no
copyleft dependencies are present.


### Apache-2.0

`github.com/coreos/go-oidc/v3/oidc`, `github.com/go-jose/go-jose/v4`, `github.com/inconshreveable/mousetrap`, `github.com/klauspost/compress/internal`, `github.com/minio/crc64nvme`, `github.com/minio/md5-simd`, `github.com/minio/minio-go/v7`, `github.com/spf13/cobra`, `go.opentelemetry.io/otel`, `go.opentelemetry.io/otel/trace`, `gopkg.in/ini.v1`

### BSD-2-Clause

`github.com/gorilla/websocket`, `github.com/redis/go-redis/v9`, `github.com/zeebo/xxh3`

### BSD-3-Clause

`github.com/go-jose/go-jose/v4/json`, `github.com/gogo/protobuf`, `github.com/google/uuid`, `github.com/klauspost/compress/s2`, `github.com/klauspost/crc32`, `github.com/spf13/pflag`, `golang.org/x/crypto`, `golang.org/x/net`, `golang.org/x/oauth2`, `golang.org/x/sync/semaphore`, `golang.org/x/sys/cpu`, `golang.org/x/text`

### MIT

`github.com/cespare/xxhash/v2`, `github.com/dustin/go-humanize`, `github.com/golang-jwt/jwt/v5`, `github.com/jackc/pgpassfile`, `github.com/jackc/pgservicefile`, `github.com/jackc/pgx/v5`, `github.com/jackc/puddle/v2`, `github.com/klauspost/cpuid/v2`, `github.com/larksuite/oapi-sdk-go/v3`, `github.com/philhofer/fwd`, `github.com/rivo/uniseg`, `github.com/rs/xid`, `github.com/tinylib/msgp/msgp`, `go.uber.org/atomic`, `go.yaml.in/yaml/v3`, `gopkg.in/yaml.v3`


## Python engine (production dependencies)

`pymupdf` was removed because it is AGPL-3.0 (or commercial); PDF text, page-count and metadata extraction now use `pypdf` (BSD-3-Clause).

### Apache-2.0

`aiofile==3.12.3`, `aiohttp==3.14.5`, `aiosignal==1.4.0`, `anthropic==2.8.0`, `argcomplete==3.8.0`, `asyncpg==0.32.0`, `caio==0.12.10`, `cryptography==50.0.2`, `distro==1.9.0`, `fastmcp-slim==4.2.6`, `flatbuffers==25.12.19`, `frozenlist==1.8.0`, `google-auth==2.63.1`, `google-genai==2.34.0`, `googleapis-common-protos==1.76.0`, `grpcio==1.85.4`, `hf-xet==1.8.0`, `huggingface_hub==2.5.0`, `multidict==7.2.1`, `openai==3.60.0`, `opentelemetry-api==1.45.2`, `opentelemetry-exporter-http-transport==0.66b2`, `opentelemetry-exporter-otlp-common==0.66b2`, `opentelemetry-exporter-otlp-proto-common==1.45.2`, `opentelemetry-exporter-otlp-proto-grpc==1.45.2`, `opentelemetry-exporter-otlp-proto-http==1.45.2`, `opentelemetry-instrumentation-asgi==0.66b2`, `opentelemetry-instrumentation-fastapi==0.66b2`, `opentelemetry-instrumentation-httpx==0.66b2`, `opentelemetry-instrumentation-redis==0.66b2`, `opentelemetry-instrumentation==0.66b2`, `opentelemetry-proto==1.45.2`, `opentelemetry-sdk==1.45.2`, `opentelemetry-semantic-conventions==0.66b2`, `opentelemetry-util-http==0.66b2`, `packaging==26.4`, `playwright==1.65.3`, `prometheus_client==0.26.0`, `propcache==0.5.4`, `py-key-value-aio==0.5.0`, `pymilvus==3.0.3`, `python-multipart==0.0.34`, `regex==2026.11.30`, `requests==2.34.2`, `sniffio==1.3.1`, `structlog==26.1.0`, `tenacity==9.1.4`, `tokenizers==0.23.3`, `tzdata==2026.6`, `uiautomation==2.0.29` (Windows-only), `yarl==1.25.1`

### Apache-2.0 OR BSD-3-Clause

`python-dateutil==4.0.0`

### BSD-2-Clause

`Pygments==2.21.0`, `pyasn1==0.6.5`, `wrapt==2.5.2`

### BSD-3-Clause

`asgiref==3.13.0`, `av==19.0.2`, `click==8.5.1`, `colorama==0.4.6`, `fsspec==2026.9.0`, `httpcore2==2.17.0`, `httpcore==1.0.9`, `httpx2==2.17.0`, `httpx==0.29.0`, `idna==3.20`, `lxml==6.2.1`, `numpy==2.5.5`, `pandas==3.1.2`, `prompt_toolkit==3.0.53`, `protobuf==7.36.2`, `psutil==7.2.2`, `pycparser==3.12`, `pypdf==7.2.0`, `python-dotenv==1.2.4`, `sse-starlette==3.7.1`, `starlette==1.10.0`, `uvicorn==0.55.0`, `websockets==17.4`

### ISC

`dnspython==2.9.2`, `griffelib==2.4.1`

### MIT

`PyJWT==2.15.1`, `PyYAML==6.0.4`, `annotated-doc==0.0.7`, `annotated-types==0.8.0`, `anyio==4.16.0`, `attrs==26.1.0`,
`beartype==0.23.1`, `beautifulsoup4==4.15.0`, `cachetools==8.0.5`, `cffi==2.1.1`, `charset-normalizer==3.5.3`,
`ctranslate2==4.9.1`, `docstring_parser==0.18.0`, `exceptiongroup==1.3.2`, `executing==2.3.0`, `fastapi==0.165.0`,
`faster-whisper==1.2.1`, `filelock==4.3.2`, `genai-prices==0.2.5`, `h11==0.16.0`, `jiter==0.19.0`,
`jsonschema-specifications==2025.9.1`, `jsonschema==4.26.0`, `logfire-api==6.1.0`, `logfire-cli==0.1.21`,
`logfire-sdk==6.1.0`, `logfire==6.1.0`, `markdown-it-py==4.3.0`, `mcp-types==2.3.0`, `mcp==2.3.0`, `mdurl==0.1.2`,
`onnxruntime==1.32.0`, `pillow==13.0.0`, `platformdirs==4.14.9`, `pydantic-ai-slim==2.77.0`, `pydantic-ai==2.77.0`,
`pydantic-evals==2.77.0`, `pydantic-graph==2.77.0`, `pydantic-settings==2.16.3`, `pydantic==2.14.4`,
`pydantic_core==2.50.5`, `python-docx==1.2.0`, `redis==8.2.0`, `referencing==0.37.0`, `rich==15.0.0`,
`rpds-py==2026.9.1`, `soupsieve==4.1.4`, `tiktoken==0.14.0`, `tree-sitter==0.27.0`, `tree-sitter-bash==0.25.1`,
`tree-sitter-go==0.25.0`, `tree-sitter-java==0.23.5`, `tree-sitter-javascript==0.25.0`, `tree-sitter-python==0.25.0`,
`tree-sitter-ruby==0.23.1`, `tree-sitter-rust==0.24.2`, `tree-sitter-typescript==0.23.2`, `truststore==0.10.5`,
`typing-inspection==0.4.5`, `urllib3==2.8.0`, `wcwidth==0.9.5`

### MPL-2.0

`certifi==2026.11.20`

### MPL-2.0 AND (Apache-2.0 OR MIT)

`orjson==3.13.0`

### MPL-2.0 AND MIT

`tqdm==4.70.1`

### OTHER

`pyasn1_modules==0.4.2`, `pyperclip==1.11.0`

### PSF-2.0

`aiohappyeyeballs==2.7.1`, `pywin32==312`, `typing_extensions==4.16.0`

### Unlicense

`email-validator==2.4.0`

## PageIndex service (production dependencies)

Direct dependencies:

| Component | License |
|---|---|
| pageindex 0.4.4 | MIT (Vectify AI) |
| litellm 1.106.2 | MIT |
| mcp 2.3.0 | Apache-2.0 |
| openai-agents 0.20.0 | MIT |
| pypdfium2 5.15.2 | Apache-2.0 OR BSD-3-Clause |
| PyPDF2 3.0.1 | BSD-3-Clause |
| boto3 / botocore | Apache-2.0 |
| fastapi / pydantic / pydantic-settings | MIT |
| uvicorn / httpx / starlette / sse-starlette | BSD-3-Clause |
| redis / pyjwt / pillow / tqdm | MIT (tqdm also MPL-2.0) |
| cryptography | Apache-2.0 OR BSD-3-Clause |
| asyncpg | Apache-2.0 |
| certifi | MPL-2.0 |

## desktop-local (data-stack launcher)

| Component | License |
|---|---|
| pydantic / pydantic-settings / alembic / SQLAlchemy | MIT |
| asyncpg / cryptography | Apache-2.0 (cryptography also BSD-3-Clause) |
| redis / fakeredis | MIT / BSD-3-Clause |
| python-dotenv | BSD-3-Clause |
| embedded-postgres (package) | Apache-2.0 |
| embedded PostgreSQL / pgvector binaries | PostgreSQL License |
| psycopg2-binary | LGPL-3.0 with OpenSSL exception (dynamic import only) |

`psycopg2-binary` is a dependency of `desktop-local` used for **synchronous** SQL
(``run_sql`` / migrations / health checks via Alembic's `psycopg2` dialect). It is never
statically linked into Chiron: the application imports it dynamically inside the helper
functions, ships it as a separate wheel, and the async data path uses `asyncpg`. If
psycopg2 is ever vendored or frozen into a distribution, treat it as LGPL-3.0 (with the
upstream OpenSSL exception) and keep it dynamically linked / replaceable. The full
LGPL-3.0 text is in `licenses/LGPL-3.0.txt`.

## Bundled runtimes and services

| Component           | Version               | License                                                 | Notes                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
|---------------------|-----------------------|---------------------------------------------------------|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Playwright Chromium | Playwright 1.65.3     | Apache-2.0 (Playwright) + Chromium's BSD-style licenses | Bundled by `desktop-local/scripts/prepare_browsers.py`; browser tools fall back to system Chrome/Edge                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| Xerj (node + MCP)   | 1.0.0-rc.105 (pinned) | Apache-2.0                                              | Bundled by `desktop-local/scripts/prepare_xerj.py` from `github.com/xerj-org/xerj` releases (8 targets, SHA-256 verified). Redistribution is allowed under Apache-2.0; keep the upstream LICENSE/NOTICE files with the binary.                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| ripgrep             | 16.0.0 (pinned)       | MIT OR Unlicense (dual)                                 | Bundled by `desktop-local/scripts/prepare_ripgrep.py` from `github.com/BurntSushi/ripgrep` releases (per-asset `.sha256` verified). Used only when `RIPGREP_ENABLED=true` (default off).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| cua-driver          | 0.73.7 (pinned)       | MIT (Copyright (c) 2025 Cua AI, Inc.)                   | **desktop-local (Python/Electron) bundle only:** bundled by `desktop-local/scripts/prepare_cuadriver.py` from `github.com/trycua/cua` release `cua-driver-rs-v0.73.7` (SHA256SUMS verified). Ships only `cua-driver`, `cua-driver-uia`, `cua-cursor-theme`, `LICENSE` and `THIRD_PARTY_NOTICES.md`; `cua_driver_sdk.dll`, the Node runtime and schemas are not shipped by that bundle. Used as a built-in MCP plugin (all tools via `use_capability`); the engine runs `cua-driver telemetry disable` before connecting its MCP server. The Windows desktop release instead ships the six-file set described in "cua-driver assets in the Windows desktop release" below. |

## cua-driver assets in the Windows desktop release

The Windows desktop release (`chiron-desktop.exe`, the installer and the full
payload zip) ships the pinned `cua-driver 0.73.7` win32-x64 bundle under
`resources\cua-driver\`. The runtime files are taken unmodified from the official
`trycua/cua` GitHub Release `cua-driver-rs-v0.73.7` (commit
`fb3fb6b9a05ac64c9a3775e226814aab2718a0c9`, published `2026-12-08T12:17:09Z`);
the release archive `cua-driver-rs-0.73.7-windows-x86_64-binary.zip` has SHA-256
`6c631eabe1504c613d16567a2df245c441a7f37f11ca7818416e5085f9b2d8c3` and is
33,202,254 bytes. `resources/cua-driver/manifest.json` records every shipped
file's size and SHA-256. The release scripts re-check those sizes and digests
while staging, again before building the installer, and again against the
downloaded release artifact (only `cua-driver.exe --version` is executed).

| Shipped file (under `resources\cua-driver\`)                                                                                                               | License                 | Notes                                                                                                                                                                                                                                                                                                                                                                      |
|------------------------------------------------------------------------------------------------------------------------------------------------------------|-------------------------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `win32-x64\cua-driver.exe`, `win32-x64\cua-driver-uia.exe`, `win32-x64\cua-cursor-theme.exe`, `win32-x64\cua_driver_sdk.dll`, `win32-x64\cua_driver_abi.h` | MIT                     | Copyright (c) 2025 Cua AI, Inc. The three executables and the SDK DLL are Authenticode-signed by Cua AI, Inc.; the ABI header is distributed unchanged.                                                                                                                                                                                                                    |
| `win32-x64\cua_driver_node_runtime.node`                                                                                                                   | MPL-2.0                 | N-API runtime compatibility build derived from `uniffi-bindgen-react-native` 0.31.0-3; Authenticode-signed by Cua AI, Inc. The full upstream NOTICE, including corresponding-source and build-script pointers, is at `licenses/cua-driver-node-runtime-NOTICE.md` and `resources/cua-driver/upstream/node-runtime-NOTICE.md`. Full MPL-2.0 text at `licenses/MPL-2.0.txt`. |
| `LICENSE.md`                                                                                                                                               | MIT                     | Verbatim upstream license; also copied to `licenses/cua-driver-MIT.txt`.                                                                                                                                                                                                                                                                                                   |
| `manifest.json`, `README.md`                                                                                                                               | (project documentation) | Provenance, pinned hashes and upstream source/archive URLs.                                                                                                                                                                                                                                                                                                                |
| `upstream\node-runtime-NOTICE.md`                                                                                                                          | (notice)                | Verbatim upstream MPL-2.0 notice for the Node runtime component; also copied to `licenses/cua-driver-node-runtime-NOTICE.md`.                                                                                                                                                                                                                                              |

The upstream archive, checksums and Sigstore bundles are kept in the repository
for provenance checks but are **not** installed by the Windows release.
`scripts/stage-windows-release.ps1` copies only the runtime files, manifest,
README, license and node-runtime notice into the stage; `File /r` in
`deploy/windows/chiron-installer.nsi` embeds that whole directory. Signing the
installer or `chiron-desktop.exe` does not alter the upstream `cua-driver`
binaries, so their original Authenticode signatures remain in place.
`scripts/verify-cua-driver.ps1` is the full source-asset gate (upstream archive,
release checksums, manifest, `--version` and Authenticode); the release job uses
`scripts/verify-release-cua-driver.ps1`, which checks the staged tree without
the deliberately omitted archive.

## Windows installer (NSIS)

The Windows desktop installer is built with NSIS (`makensis.exe`). NSIS is a
build-time tool, but its runtime stub and the selected compression module are
embedded in every generated installer; `deploy/windows/chiron-installer.nsi`
uses `SetCompressor /SOLID lzma`, so the installer contains the LZMA module as well
as the NSIS stub. NSIS is not linked into `chiron-desktop.exe` or
`chiron-updater.exe`.

| Component | Version | License | Notes |
| --- | --- | --- | --- |
| NSIS | 3.13 (locally verified; CI uses the runner's `makensis.exe`, not a pinned version) | zlib/libpng (NSIS); bzip2 license (bzip2 module); Common Public License 1.0 with the special LZMA exception (LZMA module) | Copyright (C) 1999-2026 Contributors. Full upstream `COPYING` kept verbatim at `licenses/NSIS-COPYING.txt`. The LZMA special exception permits static or dynamic linking to the LZMA module without subjecting the linked code to CPL-1.0; modifications to the LZMA module files themselves remain under CPL-1.0. Chiron does not modify NSIS. If NSIS is upgraded, re-check its `COPYING` and update this row. |

The installer embeds the NSIS stub and LZMA module, so the NSIS `COPYING` (and the
unmodified LZMA module source made available by the upstream project,
https://github.com/kichik/nsis) must accompany the distributed installer. Signing
uses Microsoft's `signtool.exe` from the Windows SDK only on the build runner; it is
not redistributed. The release scripts and the generated
`chiron-release-codesign.cer` are project artifacts, not third-party components.

## Bundled WebAssembly assets

| Component                                                  | Version/source                                                                                                             | License                                                                                                 | Status                                                                                                                                                                                                                |
|------------------------------------------------------------|----------------------------------------------------------------------------------------------------------------------------|---------------------------------------------------------------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| ~~LibreDWG WebAssembly (`frontend-vue/public/wasm/cad/`)~~ | —                                                                                                                          | GPL-3.0-or-later (upstream project)                                                                     | **已移除**：不再随仓库或桌面产物分发 DWG 预览 WASM（`frontend-vue/public/wasm/` 仅含 `model/` 与 `typst/`，源码无 LibreDWG 引用）。如需恢复该能力，必须先完成 GPL 合规（许可证文本 + 对应源码提供）或改为可选组件                                                                      |
| Typst WASM (`frontend-vue/public/wasm/typst/`)             | `@myriaddreamin/typst.ts@0.7.0` / `typst-assets@0.13.1`                                                                    | Apache-2.0 (Typst / typst.ts) + DejaVu (Bitstream Vera) + OFL-1.1 + NewCM (GUST/GPL-3 + font exception) | 许可证文本随资产附带：`typst/LICENSE.txt`（Apache-2.0，取自 `typst/typst` v0.13.1）、`typst/fonts/OFL.txt`、`typst/fonts/LICENSE.DejaVu.txt`；字体清单与声明见 `typst/fonts/README.md`。NewCM 的完整 `License.txt` 未随资产复制，升级字体资产时向 `typst-assets` 同步 |
| OCCT WASM (`frontend-vue/public/wasm/model/`)              | OCCT / occt-import-js                                                                                                      | LGPL-2.1                                                                                                | `LICENSE.occt.txt` and `LICENSE.occt-import-js.txt` are present; summarize in this file.                                                                                                                              |
| SQLite WASM（构建产物 `wasm/data/sql-wasm.wasm`，不随仓库源码提交）       | `sql.js@1.14.2`（`@file-viewer/preset-all@2.4.0` → `@file-viewer/renderer-data@2.4.0` 传递依赖，见 `frontend-vue/pnpm-lock.yaml`） | MIT (sql.js); SQLite public domain                                                                      | 仅在文件查看器构建时进入 `dist/wasm/data/`；`frontend-vue/public/wasm/` 不包含该文件                                                                                                                                                     |

## Bundled ZCode plugins

| Plugin | Version | License | Notes |
|---|---|---|---|
| `visualize` | 0.1.2 | Apache-2.0 | `skills/visualize/assets/vendor/` includes Floating UI (MIT), Lucide/D3 (ISC); see `skills/visualize/LICENSE.md` |
| `design` | 0.8.0 | Apache-2.0 | `design-resources/` includes third-party templates (MIT); see the per-template `LICENSE` files |
| `skill-creator` | 0.1.0 | MIT | |
| `browser-use` | 0.5.3 | MIT | Skill text adapted for Chiron's Playwright-backed `browser_*` tools |

`pdf` / `documents` / `presentations` / `spreadsheets` are deliberately **not bundled**
in this release: their skill frontmatter declares Proprietary while the shipped
`LICENSE.txt` is Apache-2.0. See `bundled/zcode-plugins/README.md` for the license gate
and update process.

## Skills

The skills under `market/skills/` are derived from the MIT-licensed
[`obra/superpowers`](https://github.com/obra/superpowers) project at commit
`67f513f3468ad2f7dd2d05ed95ce70fce3156e1d`. The upstream copyright notice and full
MIT text are kept in `market/skills/LICENSE`; the file-by-file mapping and the one
locally modified file are recorded in `market/skills/PROVENANCE.md`.

When distributing these skills, keep both files and do not remove the upstream
copyright notice. When adding or replacing a skill, update the source commit and the
mapping first.

## License texts

Full texts for the licenses used by production dependencies live in `licenses/`:

| File                                         | License                                                                        |
|----------------------------------------------|--------------------------------------------------------------------------------|
| `licenses/Apache-2.0.txt`                    | Apache-2.0                                                                     |
| `licenses/MPL-2.0.txt`                       | MPL-2.0                                                                        |
| `licenses/LGPL-3.0.txt`                      | LGPL-3.0                                                                       |
| `licenses/PostgreSQL.txt`                    | PostgreSQL License                                                             |
| `licenses/MIT.txt`                           | MIT                                                                            |
| `licenses/BSD-2-Clause.txt`                  | BSD-2-Clause                                                                   |
| `licenses/BSD-3-Clause.txt`                  | BSD-3-Clause                                                                   |
| `licenses/pe-sign-MIT.txt`                   | MIT, verbatim upstream text (Copyright (c) 2024 REinject)                      |
| `licenses/NSIS-COPYING.txt`                  | NSIS `COPYING`: zlib/libpng, bzip2 license, CPL-1.0 and LZMA special exception |
| `licenses/cua-driver-MIT.txt`                | MIT, verbatim upstream text (Copyright (c) 2025 Cua AI, Inc.)                  |
| `licenses/cua-driver-node-runtime-NOTICE.md` | MPL-2.0 notice for `cua_driver_node_runtime.node`, verbatim upstream NOTICE    |

The SPDX texts were copied verbatim from the SPDX license-list-data repository
(https://github.com/spdx/license-list-data, `text/<SPDX-id>.txt`); they are canonical
templates, so MIT/BSD files carry `<year> <copyright holders>` placeholders rather than
project-specific copyright lines. `licenses/pe-sign-MIT.txt` and
`licenses/NSIS-COPYING.txt` are verbatim copies of those upstream packages' license
files instead. Per-package copyright notices remain with the corresponding packages
(see each package's `LICENSE` / `dist-info`).

Before publishing an installer, copy `licenses/` into the distribution's license
directory. This file is the inventory, not a substitute for the texts themselves. The
Windows release stage must ship `licenses/` (or an equivalent full license-text
bundle) alongside `LICENSE` and `THIRD_PARTY_NOTICES.md`; see the NSIS section above
for the installer's additional `COPYING` requirement.

`scripts/check_licenses.py` scans the production manifests (`go.mod`,
`python-engine/requirements.txt`, `pageindex-service/requirements.txt`,
`desktop-local/pyproject.toml`, `bundled/zcode-plugins/manifest.json`) and reports
GPL/AGPL/SSPL/Commons Clause/Unknown licenses. Run it with `make check-licenses`.
When the local evidence files `tmp/go-licenses.txt` / `tmp/python-licenses.json` are
missing, the script reports **SKIP** (exit code 2) instead of passing. It does not
scan `rust/Cargo.lock`; the Rust workspace needs a separate `cargo deny`/`cargo about`
check.
