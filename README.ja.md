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

- **高速検索エンジン刷新（v0.2.0・バックグラウンド並列・キャンセル対応）**:
  - **オンメモリ SoA ファイル名索引**: 10 万件を約 **0.3 ms** / **15 MB** で高速検索し、**`notify`** によるリアルタイム差分監視で変更を即時反映。
  - **拡張クエリ構文＆構文チップ**: スペース区切り AND・`OR` / `|`・`"フレーズ"`・`-除外`・`ext:pdf,rs`・`path:` / `dir:`・`size:`（例: `size:>10mb`）・`modified:`（例: `modified:7d`, `today`, `>YYYY-MM-DD`）・大文字小文字区別（`Aa`）・正規表現（`.*`）・`.gitignore` 尊重切替に対応。
  - **`RoaringBitmap` 日本語 1〜2 文字本文転置索引**: 1 万文書を約 **0.4 ms** で候補絞り込みし、**外部コンテンツ FTS5 v2**（`bm25()` ランク付け＋`snippet()` 抽出）と常駐 DB ワーカーで高速横断検索。
  - **OneDrive クラウドファイル保護**: オンライン専用プレースホルダを自動スキップし、不要なダウンロードを防止。変更検知（`path + mtime + size`）により新規・更新ファイルのみ `rayon` で並列抽出。
- **対応フォーマット＆即時プレビュー（外部ランタイム不要・単一 exe）**:
  - **PDF**: 純粋 Rust（`lopdf`）の `[P.N]` テキスト抽出＋抽出失敗／CID 文字化け時の **PDFium テキスト抽出フォールバック＆PDF キャッシュ**、スキャン PDF 自動検知、zlib 内包 PDFium による右ペイン **PDF ページ画像プレビュー**（`ページ画像 / テキスト` 切替、`P.x / N` ページ送り、タッチパッドピンチ `on_pinch`・`Ctrl+スクロール`・`Ctrl+=/-/0` ズーム対応）。
  - **Office（`.docx` / `.xlsx` / `.pptx`）**: ZIP + XML 純粋 Rust 抽出（シート名 `[SheetName]`・スライド番号 `[Slide N]` 付きスニペット）。
  - **テキスト / コード**: UTF-8 / UTF-16 BOM / Shift-JIS / EUC-JP 自動判定、バイナリ自動除外、**500 行超マッチ周辺ウィンドウ表示**で巨大ファイルも軽快にプレビュー。
  - **画像 / 図面**: ファイル名検索＋右ペインでの即時サムネイル＆解像度表示。
- **3 ペイン UI & キーボード操作（ノート PC 最適化・既定 `1200×720`）**:
  - **視認性＆作業効率の強化**: 結果一覧のファイル名＆スニペット内ハイライト、3 ペイン境界リサイズ＆右ペイン折りたたみ（`Ctrl+B`）、詳細インデックス進捗バー、ソート切替、検索履歴＆フォルダプリセット、右クリックメニュー拡充（ターミナル起動 / `code -g` 等）、統一 `◀ / ▶ (F3)` ジャンプ UI。
  - `Ctrl+L` / `Ctrl+F`: 検索バーへフォーカス / `↑`・`↓`: 結果選択＆右ペイン即時プレビュー
  - `F3` / `Shift+F3`: 統一ジャンプ UI による一致箇所移動
  - `PageUp` / `PageDown`: PDF ページ送り / `Ctrl+=`・`Ctrl+-`・`Ctrl+0`・`Ctrl+スクロール`・ピンチ: PDF ズーム
  - `Ctrl+B`: 右ペイン折りたたみ / `Enter`: 既定アプリで開く / `Ctrl+E`: エクスプローラーで表示 / `Ctrl+Shift+C` (`Ctrl+C`): フルパスコピー
  - `Ctrl+K` コマンドパレット、初回 3 秒サンプルワークスペース体験、エクスプローラー「送る (SendTo)」ワンクリック登録、日本語／英語・Dark／Light テーマ切替。
- **SHA-256 検証付きアップデート確認**:
  - 起動時 1 日 1 回のバックグラウンド更新確認（設定でオフ可能）＋手動確認＋SHA-256 検証付きワンクリック自己更新に対応。
  - `--features offline` でネットワーク／更新コードをコンパイル時に完全除外可能。

## v0.2.1 の主な変更点

- **残骸ゼロのアンインストール準備機能**: 設定画面の「**アンインストール準備 / アプリデータ削除**」、コマンドパレット（`Ctrl+K`）、および非 GUI の `--uninstall` / `--uninstall --yes` CLI を追加。アプリデータ・一時ファイル（`pdfium.dll` / サンプルワークスペース）・SendTo ショートカット・更新残骸を一括削除し、exe フォルダを開きます。

## v0.2.0 の主な変更点

- **検索エンジン刷新**: オンメモリ SoA ファイル名索引（10 万件 **0.3ms** / 15MB）・`RoaringBitmap` 日本語 1〜2 文字本文転置（1 万文書 **0.4ms**）・`notify` リアルタイム差分監視・外部コンテンツ FTS5 v2＋`bm25`/`snippet`・OneDrive クラウドファイル保護・PDFium テキスト抽出フォールバック＆PDF キャッシュ。
- **UI/UX 強化**: 結果一覧のファイル名＆スニペット内ハイライト、拡張構文（`OR`/`|`, `path:`/`dir:`, `size:`, `modified:`, `Aa`）＆構文チップ、3 ペイン境界リサイズ＆右ペイン折りたたみ（`Ctrl+B`）、詳細インデックス進捗バー、ソート切替、右クリックメニュー拡充（ターミナル / `code -g` 等）、検索履歴＆フォルダプリセット、500 行超マッチ周辺ウィンドウ、PDF タッチパッドピンチ（`on_pinch`）＆`Ctrl+スクロール`・`Ctrl+=/-/0` ズーム、統一 `◀ / ▶ (F3)` ジャンプ UI。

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

## アンインストール

SakuFind は単一 exe 配布でレジストリ登録を行いません。以下のいずれかの方法でアプリデータ・一時ファイル・送る (SendTo) ショートカットを残骸ゼロで削除したあと、`sakufind.exe` 本体を削除してください（検索対象の元ファイルは一切削除されません）。

- **アプリ内から削除（推奨）**: 設定画面の「**アンインストール準備 / アプリデータ削除**」またはコマンドパレット（`Ctrl+K`）→「**アンインストール準備（アプリデータを全削除して終了）**」を実行。完了後に exe のあるフォルダが開くので、`sakufind.exe` を削除します。
- **CLI で削除**: GUI を起動せずデータ類を一括削除できます。
  ```powershell
  # 確認ダイアログ付きで削除し、exe のフォルダを開く
  .\sakufind.exe --uninstall

  # 非対話で確認スキップ（自動化・スクリプト向け）
  .\sakufind.exe --uninstall --yes
  ```
- **手動削除パス**:
  - `%LOCALAPPDATA%\SakuFind\`（`index.db` / `settings.json` 等）
  - `%TEMP%\SakuFind\`（展開済み `pdfium.dll` / サンプルワークスペース）
  - `%APPDATA%\Microsoft\Windows\SendTo\SakuFind.lnk`（登録している場合）
  - exe 同階層の `sakufind.exe.old` / `sakufind.exe.part`（存在する場合）

## ライセンス

MIT License — [LICENSE](LICENSE) を参照してください。
