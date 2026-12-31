# SakuFind

[English](README.md) | [日本語](README.ja.md) | 简体中文

**SakuFind** 是一款基于 **Rust + GPUI 0.3.0** 构建的 Windows 单文件（`.exe`）高速本地文件与文档全文检索工具。支持在离线环境下同时检索文件名与文档正文（PDF、Office `.docx`/`.xlsx`/`.pptx`、源代码、纯文本与图片），并在右侧面板即时高亮预览与渲染 PDF 页面图像。

![SakuFind 全文检索与高亮预览](docs/images/sakufind-search-highlight.png)

<details>
<summary>PDF 页面图像预览与扫描版 PDF 截图</summary>

![SakuFind PDF 页面图像预览](docs/images/sakufind-pdf-preview.png)

![SakuFind 扫描版 PDF 默认图像预览](docs/images/sakufind-scanned-pdf.png)

</details>

---

## 核心特性

- **检索引擎升级（v0.2.0・后台并行・随时取消・不阻塞界面）**:
  - **内存 SoA 文件名索引**: 10 万条文件约 **0.3 ms** / **15 MB** 极速过滤，并通过 **`notify`** 实时监听文件系统增量变更。
  - **扩展查询语法与语法标签**: 支持空格 `AND`、`OR` / `|`、`"短语"`、`-排除词`、`ext:pdf,rs`、`path:` / `dir:`、`size:`（如 `size:>10mb`）、`modified:`（如 `modified:7d`, `today`, `>YYYY-MM-DD`）、区分大小写（`Aa`）、正则表达式（`.*`）与 `.gitignore` 开关。
  - **`RoaringBitmap` 1–2 字短词倒排索引**: 1 万份文档约 **0.4 ms** 精准筛选日文/ASCII 短词候选；配合**外部内容 SQLite FTS5 v2**（`bm25()` 排序与 `snippet()` 摘要）及常驻 DB 工作线程。
  - **OneDrive 云端占位文件保护**: 自动跳过仅在线占位符而不触发下载；基于 `path + mtime + size` 仅使用 `rayon` 并行提取新增或修改的文档。
- **多格式文档解析与右侧即时预览（单 exe，无需外部运行时）**:
  - **PDF**: 纯 Rust（`lopdf`）提取 `[P.N]` 页码文本，并在解析失败/乱码时自动启用 **PDFium 文本提取回退与 PDF 缓存**；自动识别扫描版 PDF；内置 zlib 压缩 PDFium 实现右侧 **PDF 页面图像预览**（支持「页面图像 / 文本」切换、`P.x / N` 翻页、触控板捏合 `on_pinch`、`Ctrl+滚轮` 及 `Ctrl+=`/`-`/`0` 缩放）。
  - **Office (`.docx` / `.xlsx` / `.pptx`)**: 纯 Rust ZIP + XML 提取，附带工作表名 `[SheetName]` 与幻灯片编号 `[Slide N]` 摘要。
  - **文本与代码**: 自动识别 UTF-8 / UTF-16 BOM / Shift-JIS / EUC-JP 编码并安全跳过二进制文件；超过 **500 行**的大文件采用命中周边窗口预览，保持流畅。
  - **图片 / 图纸**: 文件名检索 + 右侧缩略图与分辨率信息即时预览。
- **三栏键盘优先交互（默认 `1200×720` 适配笔记本屏幕）**:
  - **UI/UX 全面强化**: 结果列表文件名与摘要内高亮、三栏拖拽调整宽度与右侧栏折叠（`Ctrl+B`）、详细索引进度条、排序切换、搜索历史与文件夹预设、扩展右键菜单（打开终端 / `code -g` 等）以及统一 `◀ / ▶ (F3)` 跳转 UI。
  - `Ctrl+L` / `Ctrl+F`: 聚焦搜索框 · `↑` / `↓`: 切换结果并实时预览
  - `F3` / `Shift+F3`: 通过统一跳转 UI 切换上一处/下一处命中
  - `PageUp` / `PageDown`: PDF 翻页 · `Ctrl+=` / `Ctrl+-` / `Ctrl+0` / `Ctrl+滚轮` / 捏合: PDF 缩放
  - `Ctrl+B`: 折叠右侧预览栏 · `Enter`: 默认应用打开 · `Ctrl+E`: 在资源管理器中定位 · `Ctrl+Shift+C`: 复制完整路径
  - `Ctrl+K` 命令面板、一键生成示例工作区、资源管理器「发送到 (SendTo)」一键注册、日/英界面与深色/浅色主题。
- **SHA-256 校验自动更新**:
  - 启动时每日后台检查一次 GitHub Releases（可在设置中关闭），支持 SHA-256 校验一键原地更新；`--features offline` 编译期彻底剔除所有网络与更新逻辑。

## v0.2.1 更新亮点

- **零残留卸载准备功能**: 新增「设置 → 卸载准备 / 删除应用数据」、命令面板（`Ctrl+K`）操作以及无界面 CLI（`--uninstall` / `--uninstall --yes`），可一键清除应用数据、临时文件（`pdfium.dll` 与示例工作区）、SendTo 快捷方式及更新残留，然后打开 exe 所在目录。

## v0.2.0 更新亮点

- **检索引擎重构**: 内存 SoA 文件名索引（10 万条 **0.3ms** / 15MB）、`RoaringBitmap` 1–2 字短词正文倒排（1 万文档 **0.4ms**）、`notify` 实时增量监听、外部内容 FTS5 v2 + `bm25`/`snippet`、OneDrive 云文件保护、PDFium 文本回退与 PDF 缓存。
- **UI/UX 增强**: 结果文件名与摘要高亮、扩展语法（`OR`/`|`, `path:`/`dir:`, `size:`, `modified:`, `Aa`）与语法标签、三栏拖拽调整与右侧栏折叠（`Ctrl+B`）、详细索引进度条、排序切换、右键菜单扩展（终端 / `code -g` 等）、搜索历史与文件夹预设、500 行以上命中窗口预览、PDF 触控板捏合（`on_pinch`）/`Ctrl+滚轮`/`Ctrl+=/-/0` 缩放、统一 `◀ / ▶ (F3)` 跳转 UI。

## 编译与测试

```powershell
# 单元测试
cargo test

# Clippy 检查
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --features offline -- -D warnings

# 正式发布编译（单 exe）
cargo build --release

# 完全离线构建（无网络代码）
cargo build --release --features offline --bin nandemo-kensaku-kun
```

## 卸载

SakuFind 以单文件 exe 分发，不写入 Windows 注册表。可通过以下任一方式零残留删除应用数据、临时文件及可选的 SendTo 快捷方式，然后删除 `sakufind.exe` 本体（不会触碰你的原始文件）：

- **应用内删除（推荐）**: 打开 **设置** → **卸载准备 / 删除应用数据**（或按 `Ctrl+K` 执行卸载准备并退出）。清理完成后会自动打开 `sakufind.exe` 所在文件夹。
- **通过 CLI 删除**: 无需启动 GUI 或 SQLite：
  ```powershell
  # 交互确认并在资源管理器中定位 exe
  .\sakufind.exe --uninstall

  # 非交互模式（跳过确认）
  .\sakufind.exe --uninstall --yes
  ```
- **手动删除路径**:
  - `%LOCALAPPDATA%\SakuFind\`（`index.db`、`settings.json` 等）
  - `%TEMP%\SakuFind\`（解压的 `pdfium.dll`、示例工作区）
  - `%APPDATA%\Microsoft\Windows\SendTo\SakuFind.lnk`（若已注册）
  - exe 同目录下的 `sakufind.exe.old` / `sakufind.exe.part`（若存在）

## 开源协议

MIT License — 详见 [LICENSE](LICENSE)。
