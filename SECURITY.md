# Security Policy

## Supported versions

Only the latest published desktop release receives security fixes. Older versions
may be asked to upgrade before a report is investigated.

## Reporting a vulnerability

**Do not open a public issue for a security problem.**

Report privately through GitHub Security Advisories:

<https://github.com/Athenavi/chiron/security/advisories/new>

Please include:

- affected version / commit;
- reproduction steps or a minimal proof of concept;
- impact assessment (what an attacker can read, change or execute);
- whether the issue requires local access, a malicious project, a malicious plugin,
  or only network reachability.

We aim to acknowledge reports within 3 business days and will coordinate disclosure
after a fix is available. Please do not publish details before that.

## Scope

In scope:

- the Go gateway, Python engine, Electron shell and bundled local data stack;
- authentication/authorization, tenant isolation, sandbox/shadow workspace boundaries;
- credential storage and the Git push/PR credential flow;
- update manifest/download handling;
- MCP/plugin installation and command execution boundaries;
- path traversal, command injection, SSRF and secret exposure.

Out of scope (unless it escalates beyond the documented boundary):

- vulnerabilities requiring a compromised OS account or physical access;
- third-party model providers or external services;
- issues that only reproduce with `CHIRON_ALLOW_UNPINNED_DEPS=1` or other explicitly
  unsafe development overrides;
- denial of service caused solely by a user running an intentionally unbounded local
  command.

## Secrets in reports

Never paste real API keys, tokens, passwords or private keys into an issue,
advisory or log excerpt. Redact them; a fingerprint (first/last few characters) is
enough for identification.

## Dependency and release security

- Python dependencies are installed from a hash-pinned `requirements.lock` when
  available; the desktop installer refuses to run without a verifiable lock unless
  the operator explicitly opts into unpinned installation.
- Release artifacts are checksum-verified and update installers carry an Ed25519
  signature that the desktop client verifies against its embedded public key
  (`frontend-vue/electron/update-pubkey.cjs`) before launching the installer.
  Windows Authenticode signing is wired into the release workflow when the
  `WIN_CSC_LINK` / `WIN_CSC_KEY_PASSWORD` secrets are configured. The marketplace
  plugin signing root is not yet built in (see
  `docs/prd-gpui-kit-rewrite.md` §10); until then, treat the GitHub release
  channel as the trust root.
- Bundled third-party components and licenses are listed in `THIRD_PARTY_NOTICES.md`.
