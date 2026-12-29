# SakuFind

[English](README.md) | 日本語 | [简体中文](README.zh-CN.md)

**SakuFind** は、図面・仕様書 PDF・Office 文書・ソースコード・画像が混在するローカルフォルダから、**ファイル名と本文の両方をオフラインで爆速横断検索**し、右ペインで即座にプレビュー・起動できる Windows デスクトップアプリ（Rust + GPUI 0.3.0 単一 exe）です。

![SakuFind 日本語横断検索＆ハイライトプレビュー](docs/images/sakufind-search-highlight.png)

<details>
<summary>PDF ページ画像プレビュー＆スキャン PDF 表示のスクリーンショット</summary>

![SakuFind PDF ページ画像プレビュー](docs/images/sakufind-pdf-preview.png)

![SakuFind スキャン PDF 既定ページ画像表示](docs/images/sakufind-scanned-pdf.png)

</details>

---

## 主な機能

- **ハイブリッド検索エンジン（バックグラウンド並列・キャンセル対応）**:
  - **ファイル名並列走査** (`ignore::WalkBuilder`): スペース区切り AND・`"フレーズ"`・`-除外`・`ext:pdf,rs`・正規表現 (`.*`)・更新日時／サイズ絞り込み・`.gitignore` 尊重切替に対応。
  - **ローカル本文横断キャッシュ** (`rusqlite` bundled SQLite FTS5 `trigram` ＋ 1〜2 文字日本語向け自動フォールバック): `path + mtime + size` で変更検知し、新規・更新ファイルのみ `rayon` で並列抽出。
- **対応フォーマット＆即時プレビュー（外部ランタイム不要・単一 exe）**:
  - **PDF**: 純粋 Rust による `[P.N]` ページ番号付きテキスト抽出＋スキャン PDF 自動検知、さらに zlib 内包 PDFium による右ペイン **PDF ページ画像プレビュー**（`ページ画像 / テキスト` 切替、`P.x / N` ページ送り、スキャン PDF は既定でページ画像表示）。
  - **Office（`.docx` / `.xlsx` / `.pptx`）**: ZIP + XML 純粋 Rust 抽出（シート名 `[SheetName]`・スライド番号 `[Slide N]` 付きスニペット）。
  - **テキスト / コード**: UTF-8 / UTF-16 BOM / Shift-JIS / EUC-JP 自動判定、バイナリ自動除外。
  - **画像 / 図面**: ファイル名検索＋右ペインでの即時サムネイル＆解像度表示。
- **3 ペイン UI & キーボード操作（ノート PC 最適化・既定 `1200×720`）**:
  - `Ctrl+L` / `Ctrl+F`: 検索バーへフォーカス
  - `↑` / `↓`: 結果選択＆右ペイン即時プレビュー
  - `F3` / `Shift+F3`: 右ペインの本文ハイライト一致箇所ジャンプ
  - `PageUp` / `PageDown`: PDF ページ画像プレビューのページ送り
  - `Enter`: 既定アプリで開く / `Ctrl+E`: エクスプローラーで表示 / `Ctrl+Shift+C` (`Ctrl+C`): フルパスコピー
  - `Ctrl+K` コマンドパレット、初回 3 秒サンプルワークスペース体験、エクスプローラー「送る (SendTo)」ワンクリック登録、日本語／英語・Dark／Light テーマ切替。
- **SHA-256 検証付きアップデート確認**:
  - 起動時 1 日 1 回のバックグラウンド更新確認（設定でオフ可能）＋手動確認＋SHA-256 検証付きワンクリック自己更新に対応。
  - `--features offline` でネットワーク／更新コードをコンパイル時に完全除外可能。

## ビルド・テスト

```powershell
# ユニットテスト
cargo test

# Clippy 検証（通常版・offline 版）
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --features offline -- -D warnings

# 通常リリースビルド（単一 exe）
cargo build --release

# 完全オフラインビルド（ネットワーク処理完全除外）
cargo build --release --features offline --bin nandemo-kensaku-kun
```

## ライセンス

MIT License — [LICENSE](LICENSE) を参照してください。
