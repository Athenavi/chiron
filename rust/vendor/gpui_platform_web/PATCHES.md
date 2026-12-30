# Vendored `gpui_platform_web` patch notes

## Provenance

- Upstream crate: `gpui_platform_web` **0.3.0** from crates.io
  (`https://crates.io/crates/gpui_platform_web/0.3.0`,
  repository `https://github.com/zed-industries/gpui`, path in VCS
  `crates/gpui_platform_web`).
- Upstream source commit recorded by the published crate:
  `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`.
- Crate checksum from the registry index / Chiron lockfile:
  `2d7d976cfb355527f06b3b5733649b0f0403dbf4187b8fb4c28bd2ce835cf5fa`.
- Copied verbatim from the local Cargo registry
  (`registry/src/index.crates.io-1949cf8c6b5b557f/gpui_platform_web-0.3.0`),
  except for the changes listed below.
- License: Apache-2.0. `LICENSE-APACHE` is the upstream license file shipped by
  the crate; `LICENSE` is an identical copy for tools that look for that name.
- Chiron wires this copy in with
  `[patch.crates-io] gpui_platform_web = { path = "vendor/gpui_platform_web" }`
  in `rust/Cargo.toml`. No dependency versions were changed.

## Local changes

1. **Selection-bounded input diff (bug fix).**
   - New `src/input_diff.rs`: pure UTF-16 diff recovery (`diff_input`) with
     native unit tests. It is compiled for wasm and for tests
     (`#[cfg(any(target_family = "wasm", test))]` in
     `src/gpui_platform_web.rs`).
   - `src/events.rs` (`register_input`): replaced the inline full-value
     prefix/suffix diff with `diff_input`. The mirror's stored (pre-edit)
     selection now bounds the diff: the common prefix cannot extend left of
     the selection start and the common suffix cannot extend right of the
     selection end. Previously a full-selection replacement whose new text
     shared a prefix with the old text imported only the tail of the new text
     (for example `Ctrl+A` followed by one `Input.insertText` of a replacement
     JSON object lost `{"path":"edit.txt","content":"`), so the application's
     draft was a fragment and failed JSON validation.
   - Preserved behaviour: the post-edit caret still anchors the suffix for IME
     edits when it verifies, the greedy common suffix remains the non-IME
     fallback, removal counts stay relative to the stored selection, and all
     offsets/lengths remain UTF-16 code units. Diff boundaries are also moved
     outward if they would split a UTF-16 surrogate pair, so the inserted text
     is never lossy for emoji.
   - Covered by native tests in `src/input_diff.rs` for the reported JSON
     replacement, full/partial selection replacement, shared prefix/suffix
     overlap, pure insertion/deletion, Chinese and emoji text, IME-style
     commits, caret anchoring/fallback, and surrogate-pair boundaries.
2. **Standalone workspace marker.**
   - Added an empty `[workspace]` table to `Cargo.toml` so the copy is not
     absorbed into Chiron's `rust/` workspace and its native tests can run via
     `cargo test --manifest-path rust/vendor/gpui_platform_web/Cargo.toml`.
     The registry-normalized `Cargo.toml` has no workspace-inherited fields
     left, so this needs no other manifest changes. `Cargo.toml.orig` and
     `Cargo.lock` shipped by the registry are kept untouched for provenance.
3. **Native-test module gating.**
   - `src/gpui_platform_web.rs` now compiles `glyph_cache` and
     `run_replacements` only for wasm. Upstream marks them
     `cfg(any(target_family = "wasm", test))`, but crates.io's normalized
     `Cargo.toml` drops the path-only `gpui`/`gpui_util` dev-dependencies
     those modules' native tests need, so `cargo test` on the published crate
     does not compile. Gating them off for non-wasm keeps the new
     `input_diff` tests runnable with the dependencies the registry manifest
     actually declares. Their code is unchanged and still compiled for wasm.

No other source, dependency, feature, or lint changes were made.

## Maintenance

- This is a temporary downstream patch, not a fork to track upstream. Remove
  `[patch.crates-io]` and the `vendor/` directory after upgrading to an
  upstream `gpui_platform_web` release that contains an equivalent fix; do that
  upgrade in a separate PR with the browser E2E regression from
  `reports/browser-e2e-input-fix.md`.
- When touching `src/events.rs`, keep the import of `crate::input_diff` in sync
  and re-run the vendor crate's native tests plus Chiron's wasm build/clippy.
- Upstream status was not verified as part of this patch; treat every crate
  upgrade as potentially discarding the fix and re-run the regression first.
