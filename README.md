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

- **High-Speed Search Engine (v0.2.0 — Non-Blocking & Cancellable)**:
  - **In-Memory SoA Filename Index**: scans and filters 100,000 entries in ~**0.3 ms** (~15 MB footprint) with real-time incremental updates via **`notify`** (`ReadDirectoryChangesW`).
  - **Extended Query Syntax & Chips**: space-separated `AND`, `OR` / `|`, `"quoted phrases"`, `-exclude`, `ext:pdf,rs`, `path:` / `dir:`, `size:` (e.g. `size:>10mb`), `modified:` (e.g. `modified:7d`, `today`, `>YYYY-MM-DD`), case-sensitive toggle (`Aa`), optional regex (`.*`), `.gitignore` toggle, and live syntax chips.
  - **`RoaringBitmap` Japanese 1–2 Char Content Inverted Index**: narrows 10,000+ documents in ~**0.4 ms** for short CJK/ASCII queries, paired with **external-content SQLite FTS5 v2** (`bm25()` ranking & `snippet()` extraction) and resident DB workers.
  - **Safe Local-Only Extraction**: skips OneDrive Files On-Demand cloud-only placeholders automatically without triggering downloads; extracts only changed files (`path + mtime + size`) in parallel with `rayon`.
- **Multi-Format Extraction & Preview (Single `.exe`, No External Runtime)**:
  - **PDF**: Pure-Rust `lopdf` text layer extraction with `[P.N]` page markers, automatic **PDFium text-extraction fallback** (when `lopdf` fails/garbles CID text) & PDF cache, scanned-PDF detection, and **PDF page image preview** (embedded zlib-compressed `pdfium.dll`) with `Page Image / Text` tabs, `P.x / N` paging (`PageUp` / `PageDown`), and touchpad pinch (`on_pinch`) / `Ctrl+Scroll` / `Ctrl+=`/`-`/`0` zoom.
  - **Office (`.docx` / `.xlsx` / `.pptx`)**: Pure-Rust ZIP + XML extraction with `[SheetName]` and `[Slide N]` section snippets.
  - **Text & Code**: Auto-detects UTF-8, UTF-16 BOM, Shift-JIS, and EUC-JP; skips binary blobs safely; **500+ line match-window preview** keeps huge files snappy.
  - **Images**: Filename/path search with instant right-pane thumbnail & pixel dimension metadata.
- **3-Pane Keyboard-First UX (`1200×720` Laptop-Friendly Default)**:
  - **Visual Polish & Productivity**: highlighted matches in both result filenames & snippets, resizable 3-pane splitters & collapsible right preview pane (`Ctrl+B`), detailed indexing progress bar, sort switcher, search history & folder presets, rich context menu (open terminal, `code -g`, copy path/snippet, etc.), and unified `◀ / ▶ (F3)` match jump UI.
  - `Ctrl+L` / `Ctrl+F`: Focus search bar · `↑` / `↓`: Navigate results with instant preview
  - `F3` / `Shift+F3`: Jump to next/previous highlighted match in preview
  - `PageUp` / `PageDown`: Flip pages · `Ctrl+=` / `Ctrl+-` / `Ctrl+0` / `Ctrl+Scroll` / Pinch: Zoom PDF preview
  - `Ctrl+B`: Toggle right preview pane · `Enter`: Open with default app · `Ctrl+E`: Reveal in Explorer · `Ctrl+Shift+C` / `Ctrl+C`: Copy full path
  - `Ctrl+K`: Command Palette · 3-second interactive Sample Workspace · Explorer **Send To** 1-click integration · JA / EN & Dark / Light themes
- **Auto-Update with SHA-256 Verification**:
  - Checks GitHub Releases once daily in the background (toggleable in Settings) and supports one-click SHA-256 verified self-update.
  - `--features offline` compiles out all networking/updater code for air-gapped environments.

## What's New in v0.2.1

- **Zero-Leftover Uninstall Preparation**: Added **Settings** → **Uninstall Preparation / Delete App Data**, Command Palette (`Ctrl+K`) action, and headless `--uninstall` / `--uninstall --yes` CLI to remove app data, temp files (`pdfium.dll`, sample workspace), SendTo shortcut, and updater leftovers before deleting `sakufind.exe`.

## What's New in v0.2.0

- **Search Engine Overhaul**: In-memory SoA filename index (~0.3 ms / 15 MB at 100k files), `RoaringBitmap` 1–2 char Japanese/ASCII content inverted index (~0.4 ms at 10k docs), `notify` realtime file watcher, external-content FTS5 v2 with `bm25()`/`snippet()`, OneDrive cloud-file protection, and PDFium text-extraction fallback + PDF caching.
- **UI/UX Upgrades**: Filename & snippet match highlighting, extended query syntax (`OR`/`|`, `path:`/`dir:`, `size:`, `modified:`, `Aa`) with syntax chips, resizable 3-pane splitters & right-pane collapse (`Ctrl+B`), detailed indexing progress bar, sort switcher, expanded right-click menu (terminal / `code -g`), search history & folder presets, 500+ line match-window preview, PDF touchpad pinch / `Ctrl+Scroll` / `Ctrl+=`/`-`/`0` zoom, and unified `◀ / ▶ (F3)` jump UI.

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

## Uninstall

SakuFind is distributed as a single standalone `.exe` and writes nothing to the Windows Registry. Remove all app data, temporary files, and the optional SendTo shortcut with any of the options below, then delete `sakufind.exe` itself (your original indexed files are never touched):

- **From inside the app (recommended)**: Open **Settings** → **Uninstall Preparation / Delete App Data** (or press `Ctrl+K` → **Prepare Uninstall (Delete All App Data & Exit)**). After cleanup, Explorer opens to `sakufind.exe` so you can delete the executable.
- **Via CLI**: Clean up without launching the GUI or SQLite:
  ```powershell
  # Interactive confirmation + reveal exe in Explorer
  .\sakufind.exe --uninstall

  # Non-interactive (skip confirmation prompt)
  .\sakufind.exe --uninstall --yes
  ```
- **Manual deletion paths**:
  - `%LOCALAPPDATA%\SakuFind\` (`index.db`, `settings.json`, etc.)
  - `%TEMP%\SakuFind\` (extracted `pdfium.dll`, sample workspace)
  - `%APPDATA%\Microsoft\Windows\SendTo\SakuFind.lnk` (if registered)
  - `sakufind.exe.old` / `sakufind.exe.part` next to the `.exe` (if present)

## License

MIT License — see [LICENSE](LICENSE).
