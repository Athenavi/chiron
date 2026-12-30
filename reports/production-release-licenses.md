# Production release license review (Windows / Rust)

Read-only investigation of branch `gpui-kit` with the uncommitted production-release
changes. No network access was used, no secrets/certificate material was opened, and
no code, Cargo manifest, workflow or installer script was changed.

## Scope and evidence

- Diffed `HEAD:rust/Cargo.lock` against the working-tree `rust/Cargo.lock` to find
  every newly added package/version.
- Read license fields from the published `Cargo.toml` of each crate in the local
  Cargo registry source cache (`$CARGO_HOME/registry/src/index.crates.io-.../` and
  `%USERPROFILE%\.cargo\registry\src\index.crates.io-.../`), plus each crate's
  `LICENSE*` / `COPYING` file where the published archive contains one.
- Read the local NSIS 3.13 `COPYING` (`D:\scoop\apps\nsis\current\COPYING`) and the
  `pe-sign` 0.1.10 `LICENSE` from the Cargo cache.
- Inspected `rust/Cargo.toml`, `rust/crates/chiron-update/Cargo.toml`,
  `rust/crates/chiron-server/Cargo.toml`, `rust/crates/chiron-desktop/Cargo.toml`,
  `deploy/windows/chiron-installer.nsi`, the release scripts and
  `.github/workflows/desktop-rust-release.yml`.

## 1. Newly added Rust dependencies and license conclusions

The working tree adds 34 third-party packages and two MIT workspace crates
(`chiron-update`, `chiron-server`). License expressions below are normalized SPDX;
manifests that still use the legacy `MIT/Apache-2.0` token are noted in
`THIRD_PARTY_NOTICES.md`.

### MIT OR Apache-2.0 (16)

`asn1-rs` 0.7.2, `asn1-rs-derive` 0.6.0, `asn1-rs-impl` 0.2.0, `chrono` 0.4.46,
`der-parser` 10.0.0, `iana-time-zone` 0.1.65, `iana-time-zone-haiku` 0.1.2,
`minimal-lexical` 0.2.1, `num-bigint-dig` 0.8.6, `oid-registry` 0.8.1, `rsa` 0.9.10,
`rusticata-macros` 4.1.0, `sha1` 0.10.7, `sha2` 0.10.9, `time-macros` 0.2.32,
`x509-parser` 0.18.1.

Authors/sources: Pierre Chifflier for the `asn1-rs` / `der-parser` / `oid-registry` /
`rusticata-macros` / `x509-parser` family; RustCrypto Developers for `rsa` and the
hash crates; chronotope contributors for `chrono`; the `iana-time-zone` authors;
Alex Huszagh for `minimal-lexical`; dignifiedquire and the Rust Project Developers
for `num-bigint-dig`; Jacob Pratt and Time contributors for `time-macros`.
Repository URLs are recorded per crate in `THIRD_PARTY_NOTICES.md`.

### Apache-2.0 OR MIT (13)

`cms` 0.2.3, `const-oid` 0.9.6, `der` 0.7.10, `der_derive` 0.7.3, `pem-rfc7468`
0.7.0, `pem-rfc7468` 1.0.0, `pkcs1` 0.7.5, `pkcs8` 0.10.2, `signature` 2.2.0,
`spki` 0.7.3, `tls_codec` 0.4.2, `tls_codec_derive` 0.4.2, `x509-cert` 0.2.5.
All are RustCrypto Developers crates from `github.com/RustCrypto/formats`,
`github.com/RustCrypto/traits`; `cms` points at the `formats` repository.

### MIT (4)

`data-encoding` 2.12.0 (Julien Cretin; copyright notices for Google Inc.),
`nom` 7.1.3 (Geoffroy Couprie), `pe-sign` 0.1.10 (REinject),
`synstructure` 0.13.2 (Nika Layzell).

`pe-sign` is special: its manifest has no SPDX `license` field, only
`license-file = "LICENSE"`. The published `LICENSE` is the MIT text with
`Copyright (c) 2024 REinject`; its README also states MIT. This is the only new crate
that requires handling a `license-file`-only declaration.

### Apache-2.0 (1)

`flagset` 0.4.7 (Nathaniel McCallum, `github.com/enarx/flagset`).

### Compatibility and attribution

- Every new Rust crate is MIT, Apache-2.0, or dual MIT/Apache-2.0. No new GPL, LGPL,
  AGPL, MPL, SSPL or Commons Clause dependency was found. These licenses are
  compatible with Chiron's MIT license; there is no new copyleft obligation in the
  Rust dependency graph.
- MIT requires the copyright and permission notice to be included; Apache-2.0 §4
  requires a copy of the license and retention of any `NOTICE` file. None of the 34
  new crate archives contains a `NOTICE` file, so there is no new `NOTICE` to
  propagate.
- `cms` 0.2.3 and `asn1-rs-impl` 0.2.0 publish no `LICENSE*` file in their crate
  archives. Their license expressions above are declared in the Cargo metadata of the
  published crates; the upstream repository license should still be confirmed before
  a public release.

### Already in `Cargo.lock`, newly used directly or build-only

- `tracing-subscriber` 0.3.24 — MIT (Eliza Weisman, David Barsky, Tokio Contributors);
  already a direct desktop dependency before this change, now also used by
  `chiron-server`. No version change and no new license.
- `windows-sys` 0.61.2 — MIT OR Apache-2.0 (Microsoft Corporation); version already
  in the lockfile, now a direct Windows dependency of `chiron-update`.
- `embed-resource` 3.0.12 — MIT; version already in the lockfile, now a build
  dependency of `chiron-update` and `chiron-desktop`. Build-time only; it is not
  linked into the shipped executables.

The remaining direct dependencies of the two new crates were already in
`Cargo.lock` and are not new packages.

## 2. Windows/NSIS and other release-distributed artifacts

- `deploy/windows/chiron-installer.nsi` uses `SetCompressor /SOLID lzma`. The
  generated installer therefore embeds the NSIS runtime stub and the NSIS LZMA module
  (not only the build tool). Local evidence is NSIS 3.13, whose `COPYING` states:
  NSIS itself is zlib/libpng; the bzip2 module is under the bzip2 license; the LZMA
  module is under CPL-1.0 **with a special exception** permitting static or dynamic
  linking to the LZMA module without subjecting the linked code to CPL-1.0.
  Modifications to the LZMA module files remain under CPL-1.0. Chiron does not modify
  NSIS, so its MIT code is not relicensed by the installer stub, but redistribution
  still needs the NSIS `COPYING` and upstream source availability for the unmodified
  LZMA module (https://github.com/kichik/nsis).
- The installer's third-party plugins are none: it only uses built-in NSIS macros
  (`MUI2`, `LogicLib`, `nsExec`) and standard install/uninstall sections. No
  third-party NSIS plugin binary is staged or embedded.
- `signtool.exe` is the Microsoft Windows SDK tool used on the build runner; it is
  not redistributed. The PowerShell signing scripts, the generated
  `chiron-release-codesign.cer` and the Rust-produced executables are project
  artifacts, not third-party license items. Certificate/key handling was out of
  scope and was not inspected.
- `chiron-update-tool.exe` is only a workflow artifact used by the release job; it is
  not one of the assets uploaded to the GitHub Release. It is built from the MIT
  workspace crate anyway.

## 3. Actual edits made

- `THIRD_PARTY_NOTICES.md`
  - Added a per-crate table (34 rows) for the new packages with version, SPDX
    expression, authors and upstream source.
  - Added a table for `tracing-subscriber`, `windows-sys` and `embed-resource` (already
    in the lockfile; newly direct/build-only).
  - Documented `pe-sign`'s `license-file` declaration and the two crate archives
    without an embedded `LICENSE*` file.
  - Added an NSIS section documenting the embedded zlib/libpng + bzip2 + CPL-1.0/LZMA
    situation, the `signtool` build-only usage and the source/notice obligations.
  - Added both new license files to the license-text index and noted that
    `scripts/check_licenses.py` does not scan `rust/Cargo.lock`.
- `licenses/pe-sign-MIT.txt` — new, verbatim copy of the `pe-sign` 0.1.10 `LICENSE`
  (`Copyright (c) 2024 REinject`). SHA-256:
  `24ecc54a1926f18493ce8579c0d61837a12831043880036bebb3243c10e137f6`.
- `licenses/NSIS-COPYING.txt` — new, verbatim copy of the local NSIS 3.13 `COPYING`
  (zlib/libpng + bzip2 license + CPL-1.0 + LZMA special exception). SHA-256:
  `388357c1215ff403c5ebde3a5ecd273e68f8b79a579996775245d1ee65442aba`.
- `licenses/README.md` — noted that the two new files are verbatim upstream license
  files rather than SPDX templates and must be refreshed when those components are
  upgraded.
- `reports/production-release-licenses.md` — this report.
- `scripts/stage-windows-release.ps1` — validates the required license inputs and the
  `THIRD_PARTY_NOTICES.md` references, copies the complete `licenses/` directory,
  verifies the staged files and SHA-256 hashes, and keeps the existing desktop
  `--version` check.
- `scripts/build-windows-installer.ps1` — requires all license files in the stage
  before invoking NSIS and verifies the generated installer's `FileVersion` against
  the requested release version.
- `deploy/windows/chiron-installer.nsi` — installs all 11 `licenses/` files into
  `$INSTDIR\licenses`; uninstall deletes only the known installed files and uses
  `RMDir` without `/r`, so a user-added file is not removed.
- `.github/workflows/desktop-rust-release.yml` — the release job re-verifies the
  downloaded stage/license files and the desktop `--version` against the workspace
  version; a post-package step uses 7-Zip and the ZIP central directory to assert
  that both the installer and the payload ZIP contain all 13 required
  notice/license files.
- No business code, Cargo manifest, `Cargo.lock`, signing logic or certificate/key
  material was edited. Nothing was committed.

### Packaging dry-run verification

- Local tools: NSIS 3.13 via `D:\scoop\shims\makensis.exe`, 7-Zip available.
- `stage-windows-release.ps1` ran against a temporary dummy target directory (no
  real build artifacts, no user data) and produced a stage containing the 11 license
  files, `THIRD_PARTY_NOTICES.md`, `LICENSE`, the two dummy executables and the
  dummy certificate. All required license hashes matched the repository sources.
- `build-windows-installer.ps1` built a real installer from that temporary stage.
  `makensis` reported success; the script's version check read
  `FileVersion = 2.270101.1` (`ProductVersion = 2.270101.1`, fixed raw version
  `2.27.101.1`).
- `7z l -ba` on the generated installer showed all 13 required files:
  `LICENSE`, `THIRD_PARTY_NOTICES.md`, and `licenses/` containing `Apache-2.0.txt`,
  `BSD-2-Clause.txt`, `BSD-3-Clause.txt`, `LGPL-3.0.txt`, `MIT.txt`, `MPL-2.0.txt`,
  `NSIS-COPYING.txt`, `PostgreSQL.txt`, `README.md`, `overrides.json` and
  `pe-sign-MIT.txt`. The `uninstall.exe` and NSIS `$PLUGINSDIR` entries were also
  present as expected.
- A payload ZIP created the same way as the workflow (`Compress-Archive` over the
  stage) contained the same 13 required entries.
- Negative test: removing `licenses\pe-sign-MIT.txt` from a temporary stage made
  `build-windows-installer.ps1` fail before NSIS ran with
  `stage is missing licenses\pe-sign-MIT.txt`; no installer was emitted.
- Both modified PowerShell scripts passed the PowerShell parser. The workflow YAML
  parsed, all 12 `run` blocks passed the PowerShell parser, and the workspace
  version extraction returned `2.270101.1`.

## 4. Remaining / manual follow-up

The earlier packaging gap (license texts absent from the installer and payload) is
fixed in the scripts above and verified locally. Remaining items:

1. **NSIS version is not pinned.** The workflow runs the `windows-latest` runner's
   `makensis.exe`; the local check was NSIS 3.13. The runner version and therefore
   `COPYING` / copyright year may differ. Pin the NSIS version in CI and re-verify its
   `COPYING` (or vendor the license file from the pinned version).
2. **Two missing upstream license files.** `cms` 0.2.3 and `asn1-rs-impl` 0.2.0 have
   declared license expressions but no `LICENSE*` file in the published crate. Fetch
   the upstream repository license metadata during a controlled review (not done
   here; no network) and archive the copyright/license text with the release.
3. **Full pre-existing Rust inventory is still outstanding.** `THIRD_PARTY_NOTICES.md`
   previously listed only UI-facing Rust crates and explicitly deferred the rest.
   This review covers only packages added by the release work plus three pre-existing
   direct dependencies. It is not a license audit of the whole workspace lockfile.
   Generate a complete inventory before public release.
4. **Attribution format for MIT crates.** Some published MIT license files do not
   carry a project-specific copyright line (for example `rsa` 0.9.10's `LICENSE-MIT`);
   the tables use the authors from Cargo metadata and point at the crate license
   files. A generated attribution bundle (cargo-about or equivalent) should be
   reviewed by legal for the exact copyright lines required for the release.
5. **Tooling handling of non-SPDX `license-file`.** `pe-sign` has no SPDX expression;
   `cargo-deny`/`cargo-about` policies will need an explicit reviewed exception (MIT
   based on its embedded `LICENSE`), otherwise the gate may fail or report unknown.
6. **Hard-coded license lists need maintenance.** The 11 license file names are
   repeated in the stage script, installer builder, NSIS script and workflow. All
   current files are covered and verified, but a newly added file under `licenses/`
   must be added to all four places or the installer/checks will omit it. A single
   checked-in manifest (or generated installer file list) would remove this drift.

Workflow ownership note (not changed by this license review): at review time the
`sign-release` job uses `$env:VERSION` and `$env:TAG`, which the build job writes only
to that job's `GITHUB_ENV`; no job-level value was visible in `sign-release`. The
parallel release owner should confirm those variables are provided before relying on
the new archive checks. The license checks themselves do not change the existing
version/tag logic.

## 5. Release-process check suggestions (not implemented)

- Add a Windows/Rust license gate running `cargo deny check licenses` (and
  `cargo deny check advisories`) with `--locked` over the workspace, allowing the
  expected permissive set (MIT, Apache-2.0, BSD, ISC, Zlib and dual expressions) and
  an explicit reviewed `pe-sign` exception. A `deny.toml` and CI job would be needed.
- Generate a complete third-party license bundle with `cargo-about` (or equivalent)
  as a build artifact, check it into the release stage, and fail CI if the checked-in
  `THIRD_PARTY_NOTICES.md`/`licenses/` bundle is out of date.
- Extend the license scan to Rust or add the Rust gate alongside
  `scripts/check_licenses.py`, which currently does not read `rust/Cargo.lock`.
- Pin NSIS in CI and update the bundled `COPYING` when the pin changes. The workflow
  now asserts that the installer and payload ZIP contain `THIRD_PARTY_NOTICES.md`,
  `LICENSE`, and all 11 `licenses/` files; this does not yet verify that the NSIS
  `COPYING` matches the runner's installed NSIS version.
- Optionally emit a CycloneDX SBOM for the final installer/payload and archive it
  with the release for future dependency/license review.
- Keep `cargo deny` in the existing `desktop-rust-release.yml` build job (or a
  separate required job) so a newly introduced copyleft/unknown license blocks the
  release before artifacts are signed.
