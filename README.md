# SakuFind

English | [日本語](README.ja.md) | [简体中文](README.zh-CN.md)

**SakuFind** is a fast, fully local Windows desktop file & document cross-search app built with **Rust + GPUI 0.3.0** as a single standalone `.exe`. Search both filenames and document contents across PDF, Office (`.docx`, `.xlsx`, `.pptx`), source code, text, and images — with instant right-pane text highlighting, PDF page image preview, and image thumbnails.

![SakuFind Japanese Cross-Search & Highlight](docs/images/sakufind-search-highlight.png)

<details>
<summary>PDF Page Image Preview & Scanned PDF Screenshots</summary>

![SakuFind PDF Page Image Preview](docs/images/sakufind-pdf-preview.png)

![SakuFind Scanned PDF Default Page Image](docs/images/sakufind-scanned-pdf.png)

</details>

---

## Key Features

- **Hybrid Search Engine (Non-Blocking & Cancellable)**:
  - **Fast Parallel Filename Scan** (`ignore::WalkBuilder`): instant results with space-separated `AND`, `"quoted phrases"`, `-exclude`, `ext:pdf,rs`, optional regex (`.*`), modified-date / file-size filters, and `.gitignore` toggle.
  - **Local SQLite FTS5 Content Cache** (`rusqlite` bundled FTS5 `trigram` + automatic short-token fallback for 1–2 char CJK/ASCII terms): detects changes via `path + mtime + size` and extracts only new/updated files in parallel with `rayon`.
- **Multi-Format Extraction & Preview (Single `.exe`, No External Runtime)**:
  - **PDF**: Pure-Rust text layer extraction with `[P.N]` page markers, automatic scanned-PDF detection, and **PDF page image preview** (embedded zlib-compressed `pdfium.dll`) with `Page Image / Text` tabs and `P.x / N` paging (`PageUp` / `PageDown`).
  - **Office (`.docx` / `.xlsx` / `.pptx`)**: Pure-Rust ZIP + XML extraction with `[SheetName]` and `[Slide N]` section snippets.
  - **Text & Code**: Auto-detects UTF-8, UTF-16 BOM, Shift-JIS, and EUC-JP; skips binary blobs safely.
  - **Images**: Filename/path search with instant right-pane thumbnail & pixel dimension metadata.
- **3-Pane Keyboard-First UX (`1200×720` Laptop-Friendly Default)**:
  - `Ctrl+L` / `Ctrl+F`: Focus search bar
  - `↑` / `↓`: Navigate results with instant right-pane preview
  - `F3` / `Shift+F3`: Jump to next/previous highlighted match in preview
  - `PageUp` / `PageDown`: Flip pages in PDF page image preview
  - `Enter`: Open with default app · `Ctrl+E`: Reveal in Explorer · `Ctrl+Shift+C` / `Ctrl+C`: Copy full path
  - `Ctrl+K`: Command Palette · 3-second interactive Sample Workspace · Explorer **Send To** 1-click integration · JA / EN & Dark / Light themes
- **Auto-Update with SHA-256 Verification**:
  - Checks GitHub Releases once daily in the background (toggleable in Settings) and supports one-click SHA-256 verified self-update.
  - `--features offline` compiles out all networking/updater code for air-gapped environments.

## Build & Test

```powershell
# Unit tests
cargo test

# Clippy (normal & offline builds)
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --features offline -- -D warnings

# Release build (single exe)
cargo build --release

# Fully offline stealth build (zero networking)
cargo build --release --features offline --bin nandemo-kensaku-kun
```

## License

MIT License — see [LICENSE](LICENSE).
