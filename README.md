# SakuFind (v0.1 MVP)

ローカルフォルダ内のファイル名と文書本文を、完全オフライン・単一 exe で爆速横断検索できる Windows デスクトップアプリ（Rust + GPUI 0.3.0）。

## 主な機能

- **ハイブリッド検索エンジン**:
  - **ファイル名並列走査** (`ignore::WalkBuilder` 並列走査・キャンセル対応): AND / `"フレーズ"` / `-除外` / `ext:pdf,rs` / 正規表現 / 更新日時・サイズ絞り込み / `.gitignore` 尊重切替。
  - **ローカル本文横断検索** (`rusqlite` bundled SQLite FTS5 `trigram` + 差分更新): `path + mtime + size` で変更検知し、未キャッシュ／更新ファイルのみ `rayon` で並列抽出。1〜2 文字の短い日本語クエリも自動フォールバックで確実にヒット。
- **対応フォーマット（純粋 Rust・外部ランタイム不要）**:
  - テキスト / ソースコード（UTF-8 / UTF-16 / Shift-JIS / EUC-JP 自動判定）
  - PDF（ページ番号 `[P.N]` 付きスニペット、テキスト層なしは「スキャンPDF（テキストなし）」明示、さらに zlib 内包 PDFium による右ペイン **ページ画像プレビュー＆ページ送り** に対応）
  - Office（`.docx` / `.xlsx` シート名付き / `.pptx` スライド番号付き）
  - 画像 / 図面（`.png` / `.jpg` / `.webp` / `.bmp` 等は右ペイン即時サムネイル＆解像度表示）
- **3 ペイン UI & キーボード操作（既定 1200×720・ノート PC 最適化）**:
  - `Ctrl+L` / `Ctrl+F`: 検索バーへフォーカス
  - `↑` / `↓`: 結果選択＋右ペイン即時プレビュー
  - `F3` / `Shift+F3`: 右ペインの本文ハイライト一致箇所ジャンプ
  - `PageUp` / `PageDown`: PDF ページ画像プレビューのページ送り
  - `Enter`: 既定アプリで開く / `Ctrl+E`: エクスプローラーで表示 / `Ctrl+Shift+C`: フルパスコピー
  - `Ctrl+K`: コマンドパレット / フォルダ D&D・引数起動・Explorer「送る (SendTo)」登録
  - 日本語 / 英語切替、Dark / Light テーマ、初回 3 秒サンプル試用

## ビルド・テスト

```powershell
# ユニットテスト
cargo test

# Clippy 検証
cargo clippy --all-targets -- -D warnings

# 通常リリースビルド
cargo build --release

# 完全オフライン・ステルスビルド (CompanyName = "Local Tools")
cargo build --release --features offline
```
