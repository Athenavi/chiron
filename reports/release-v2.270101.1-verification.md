# Chiron V2.270101.1 — release and installation verification

- Date: 2026-12-31 (Asia/Shanghai)
- Repository / tag: `Athenavi/chiron`, tag `V2.270101.1` at commit `f5a156f` (release assets built from this source).
- Published release: <https://github.com/Athenavi/chiron/releases/tag/V2.270101.1> (public, non-draft, marked latest at verification time).
- Build path: local `cargo build --release --locked` for `chiron-desktop` and `chiron-update --bins`; staged with `scripts/stage-windows-release.ps1`; signed with the project self-signed certificate; NSIS installer built/signed; manifest emitted and signed with the same certificate; all local checks passed. GitHub Actions run `52816792074` was cancelled after remaining queued for ~47 minutes without a runner; no hosted CI success is claimed for this release.

## Published assets

| Asset | Size (bytes) | SHA-256 |
| --- | ---: | --- |
| `chiron-desktop-2.270101.1-win-x64-setup.exe` | 11,634,408 | `c74622587dc894d608b195dd85d048cb27b989323648e27fc48f3efb721908c4` |
| `chiron-desktop-2.270101.1-win-x64-payload.zip` | 16,544,306 | `157bf47cdc468e9284f1fdee8d2f215e861ff0825562cffbd367823ff692c35d` |
| `chiron-update.json` | 5,066 | `04f2a210fe74a75738e3c38c344b94e0b54fe7abcc56a7df5179148712c37574` |
| `SHA256SUMS.txt` | 310 | checksums for the three assets above |

Certificate SHA-256: `835fdb22c2417bde41785937ebb87f8e00505820a03a4cd753f3e86ac9e9efb9` (self-signed project release certificate; private key kept outside the repository).

## Verification evidence

- `gh release download V2.270101.1` downloaded all assets to a fresh temporary directory.
- SHA-256 of downloaded setup, payload and signed manifest matched `SHA256SUMS.txt` (`HASH_OK` for all three).
- `chiron-update-tool verify --envelope chiron-update.json` passed with pinned anchor `835fdb22…9efb9`, version `2.270101.1`, `tag=V2.270101.1`, `files=16`.
- `chiron-update-tool check --current-version 2.270101.1` fetched the live GitHub `latest/download/chiron-update.json` manifest, verified its pinned signature and reported `up-to-date current=2.270101.1 latest=2.270101.1`. An older current version `2.270101.0` is correctly refused by the manifest's `min_updater_version=2.270101.1`.
- `scripts/verify-release-signature.ps1` passed for the downloaded installer and the installed `chiron-desktop.exe` / `chiron-updater.exe` on pinned certificate chain and timestamp presence; Windows trust-store warning is expected for a self-signed certificate (pinned verification passed).
- Silent install from the downloaded published installer: `/S` exit code `0`; installed under `%LOCALAPPDATA%\Programs\Chiron Desktop`; installed `chiron-desktop.exe --version` printed `Chiron 2.270101.1` (exit 0). Installer file version `2.27.101.1` maps to semantic version `2.270101.1`.
- The existing old Electron install `%LOCALAPPDATA%\Programs\Chiron` remained present; old `%APPDATA%\Chiron` directory timestamp was unchanged after install. New data root is `%APPDATA%\Chiron\v2`.
- License files and `THIRD_PARTY_NOTICES.md` were present in the staged tree and installer/payload checks (NSIS/pe-sign upstream texts included).

## Still incomplete / not verified

- Desktop cloud connection mode + DPAPI token login, server device bridge (Ed25519/tickets/WebSocket), cua-driver MCP + user consent, and the in-app update check/consent/download/rollback UI are **not enabled in this release** and were not verified. This release is the signed Rust desktop baseline; the remaining production features must continue in code and in a subsequent version.
- Real GUI launch/IME/high-DPI/RTL/SmartScreen manipulation was not performed (CUA app-access authorization remained unavailable); only silent installation and command-line version verification were done.
- Uninstall, upgrade from a second release, delta publication from a real previous release (no base exists for the first version), and GitHub-hosted Actions execution remain to be verified later.
