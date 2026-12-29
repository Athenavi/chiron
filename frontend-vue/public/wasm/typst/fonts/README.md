# Typst Font Assets

This directory vendors the default `text` font assets used by `@myriaddreamin/typst.ts`.

Source: `typst-assets@v0.13.1`, `files/fonts/`

The files are copied into `wasm/typst/fonts/` by File Viewer asset tooling so Typst previews do not fetch fonts from public CDNs at runtime. Keep the filenames stable because `typst.ts` resolves them by name.

## Fonts and licenses

| Files                            | Family              | License                                                                | License text         |
|----------------------------------|---------------------|------------------------------------------------------------------------|----------------------|
| `DejaVuSansMono*.ttf`            | DejaVu Sans Mono    | Bitstream Vera Fonts License + Arev (DejaVu changes are public domain) | `LICENSE.DejaVu.txt` |
| `LibertinusSerif*.otf`           | Libertinus Serif    | SIL Open Font License 1.1                                              | `OFL.txt`            |
| `NewCM10*.otf`, `NewCMMath*.otf` | New Computer Modern | GUST Font License / GPL-3 with font exception (upstream `License.txt`) | upstream             |

The Typst compiler WASM in the parent directory is Apache-2.0; see `../LICENSE.txt`
(text from `typst/typst` v0.13.1) and the `@myriaddreamin/typst.ts` package license (Apache-2.0).
