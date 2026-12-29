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

- **混合检索引擎（后台并行・随时取消・不阻塞界面）**:
  - **高速并行文件名扫描** (`ignore::WalkBuilder`): 支持空格 `AND`、`"短语"`、`-排除词`、`ext:pdf,rs`、正则表达式 (`.*`)、修改时间/文件大小筛选及 `.gitignore` 开关。
  - **本地 SQLite FTS5 全文缓存** (`rusqlite` 内置 FTS5 `trigram` + 1–2 字短词自动回退): 通过 `path + mtime + size` 增量检测变更，仅使用 `rayon` 并行提取新增或修改的文档。
- **多格式文档解析与右侧即时预览（单 exe，无需外部运行时）**:
  - **PDF**: 纯 Rust 提取带 `[P.N]` 页码标记的文本层并自动识别无文本层的扫描版 PDF；内置 zlib 压缩 PDFium 实现右侧 **PDF 页面图像预览**（支持「页面图像 / 文本」切换与 `P.x / N` 翻页，扫描版 PDF 默认直接显示页面图像）。
  - **Office (`.docx` / `.xlsx` / `.pptx`)**: 纯 Rust ZIP + XML 提取，附带工作表名 `[SheetName]` 与幻灯片编号 `[Slide N]` 摘要。
  - **文本与代码**: 自动识别 UTF-8 / UTF-16 BOM / Shift-JIS / EUC-JP 编码并安全跳过二进制文件。
  - **图片 / 图纸**: 文件名检索 + 右侧缩略图与分辨率信息即时预览。
- **三栏键盘优先交互（默认 `1200×720` 适配笔记本屏幕）**:
  - `Ctrl+L` / `Ctrl+F`: 聚焦搜索框 · `↑` / `↓`: 切换结果并实时预览
  - `F3` / `Shift+F3`: 跳转到下一处/上一处正文高亮命中
  - `PageUp` / `PageDown`: PDF 页面图像翻页
  - `Enter`: 默认应用打开 · `Ctrl+E`: 在资源管理器中定位 · `Ctrl+Shift+C`: 复制完整路径
  - `Ctrl+K` 命令面板、一键生成示例工作区、资源管理器「发送到 (SendTo)」一键注册、日/英界面与深色/浅色主题。
- **SHA-256 校验自动更新**:
  - 启动时每日后台检查一次 GitHub Releases（可在设置中关闭），支持 SHA-256 校验一键原地更新；`--features offline` 编译期彻底剔除所有网络与更新逻辑。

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

## 开源协议

MIT License — 详见 [LICENSE](LICENSE)。
