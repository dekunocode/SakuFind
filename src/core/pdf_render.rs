use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use flate2::read::ZlibDecoder;
use pdfium_render::prelude::*;
use sha2::{Digest, Sha256};

use crate::app_meta::DATA_DIR_NAME;
use crate::core::extract::MAX_STORED_CHARS;
use crate::core::types::normalize_path_key;

static PDFIUM_DLL_ZLIB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pdfium.dll.zlib"));
static EXTRACTED_DLL_PATH: OnceLock<Result<PathBuf, String>> = OnceLock::new();
/// Serializes PDFium calls so rapid background render cancellations and text extraction never race.
static PDFIUM_RENDER_LOCK: Mutex<()> = Mutex::new(());
/// Number of preview page render requests waiting for `PDFIUM_RENDER_LOCK`.
/// Background text extraction yields between small page chunks whenever this is > 0.
static PREVIEW_RENDER_WAITING: AtomicUsize = AtomicUsize::new(0);

/// Maximum number of open PDF byte buffers cached in RAM for instant page flipping.
const MAX_CACHED_PDF_DOCS: usize = 2;
/// Skip caching individual PDFs larger than 32 MiB to keep RAM bounded.
const MAX_CACHED_PDF_BYTES: usize = 32 * 1024 * 1024;
/// Pages extracted per lock acquisition during PDFium fallback text extraction.
const PDFIUM_TEXT_CHUNK_PAGES: usize = 4;

struct CachedPdfBytes {
    path_key: String,
    mtime_secs: i64,
    size: u64,
    bytes: Arc<Vec<u8>>,
}

static PDF_BYTES_CACHE: OnceLock<Mutex<Vec<CachedPdfBytes>>> = OnceLock::new();
static PDF_BYTES_CACHE_HITS: AtomicU64 = AtomicU64::new(0);

fn bytes_cache() -> &'static Mutex<Vec<CachedPdfBytes>> {
    PDF_BYTES_CACHE.get_or_init(|| Mutex::new(Vec::with_capacity(MAX_CACHED_PDF_DOCS)))
}

struct PreviewPriorityGuard;
impl PreviewPriorityGuard {
    fn acquire() -> Self {
        PREVIEW_RENDER_WAITING.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for PreviewPriorityGuard {
    fn drop(&mut self) {
        PREVIEW_RENDER_WAITING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Raw BGRA bitmap produced by PDFium (`PdfBitmapFormat::BGRA` + `set_reverse_byte_order(false)`),
/// ready to wrap directly into `gpui::RenderImage` with zero channel swap.
#[derive(Clone)]
pub struct RenderedPdfPage {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub page_index: usize,
    pub page_count: usize,
}

/// Clears the 2-slot PDF raw byte LRU cache (e.g. on manual rescan or cache clear).
pub fn clear_pdf_bytes_cache() {
    if let Ok(mut guard) = bytes_cache().lock() {
        guard.clear();
    }
}

/// Total cache hits served by the PDF byte LRU cache (used for diagnostics and tests).
#[cfg(test)]
pub fn pdf_bytes_cache_hits() -> u64 {
    PDF_BYTES_CACHE_HITS.load(Ordering::Relaxed)
}

/// Reads PDF bytes with a 2-entry LRU cache validated by `(path_key, mtime_secs, size)` so
/// flipping pages in preview never re-reads the PDF file from disk.
pub fn load_pdf_bytes_cached(path: &Path) -> Result<Arc<Vec<u8>>, String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("Failed to stat PDF '{}': {e}", path.display()))?;
    let size = meta.len();
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64);
    let key = normalize_path_key(path);

    if let Ok(mut guard) = bytes_cache().lock()
        && let Some(pos) = guard
            .iter()
            .position(|e| e.path_key == key && e.mtime_secs == mtime_secs && e.size == size)
    {
        let entry = guard.remove(pos);
        let bytes = Arc::clone(&entry.bytes);
        guard.push(entry);
        PDF_BYTES_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
        return Ok(bytes);
    }

    let raw =
        fs::read(path).map_err(|e| format!("Failed to read PDF '{}': {e}", path.display()))?;
    let arc_bytes = Arc::new(raw);

    if arc_bytes.len() <= MAX_CACHED_PDF_BYTES
        && let Ok(mut guard) = bytes_cache().lock()
    {
        guard.retain(|e| e.path_key != key);
        if guard.len() >= MAX_CACHED_PDF_DOCS {
            guard.remove(0);
        }
        guard.push(CachedPdfBytes {
            path_key: key,
            mtime_secs,
            size,
            bytes: Arc::clone(&arc_bytes),
        });
    }

    Ok(arc_bytes)
}

/// Extracts the embedded zlib-compressed `pdfium.dll` once to `%TEMP%\SakuFind\<hash>\pdfium.dll`.
pub fn ensure_pdfium_dll() -> Result<PathBuf, String> {
    EXTRACTED_DLL_PATH.get_or_init(extract_dll_inner).clone()
}

fn extract_dll_inner() -> Result<PathBuf, String> {
    let mut hasher = Sha256::new();
    hasher.update(PDFIUM_DLL_ZLIB);
    let digest = hasher.finalize();
    let hash_prefix: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();

    let dir = std::env::temp_dir().join(DATA_DIR_NAME).join(hash_prefix);
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create PDFium temp dir: {e}"))?;

    let dll_path = dir.join("pdfium.dll");
    let marker_path = dir.join("pdfium.ready");

    if dll_path.exists() && marker_path.exists() {
        return Ok(dll_path);
    }

    let tmp_path = dir.join(format!("pdfium.{}.tmp", std::process::id()));
    {
        let mut decoder = ZlibDecoder::new(BufReader::new(PDFIUM_DLL_ZLIB));
        let mut out = File::create(&tmp_path)
            .map_err(|e| format!("Failed to create temporary pdfium.dll: {e}"))?;
        let mut buf = [0u8; 65536];
        loop {
            let n = decoder
                .read(&mut buf)
                .map_err(|e| format!("Failed to decompress pdfium.dll: {e}"))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])
                .map_err(|e| format!("Failed to write pdfium.dll: {e}"))?;
        }
        out.flush()
            .map_err(|e| format!("Failed to flush pdfium.dll: {e}"))?;
    }

    if !dll_path.exists() {
        if let Err(err) = fs::rename(&tmp_path, &dll_path) {
            if !dll_path.exists() {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("Failed to place pdfium.dll: {err}"));
            }
            let _ = fs::remove_file(&tmp_path);
        }
    } else {
        let _ = fs::remove_file(&tmp_path);
    }

    let _ = fs::write(&marker_path, b"ok");
    Ok(dll_path)
}

fn init_pdfium() -> Result<Pdfium, String> {
    let dll_path = ensure_pdfium_dll()?;
    match Pdfium::bind_to_library(&dll_path) {
        Ok(bindings) => Ok(Pdfium::new(bindings)),
        Err(PdfiumError::PdfiumLibraryBindingsAlreadyInitialized) => Ok(Pdfium::default()),
        Err(err) => Err(format!("Failed to initialize PDFium: {err}")),
    }
}

/// Renders a 0-based page of `path` into tightly packed BGRA pixels scaled to fit within `max_dim`.
/// Uses the 2-document PDF byte LRU cache and signals priority over background PDFium text extraction.
pub fn render_pdf_page_bgra(
    path: &Path,
    page_index: usize,
    max_dim: u32,
    cancel: &AtomicBool,
) -> Result<Option<RenderedPdfPage>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }

    let bytes = load_pdf_bytes_cached(path)?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }

    let _priority = PreviewPriorityGuard::acquire();
    let _guard = PDFIUM_RENDER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }

    let pdfium = init_pdfium()?;
    let doc = pdfium
        .load_pdf_from_byte_slice(&bytes, None)
        .map_err(|e| format!("Failed to open PDF '{}': {e}", path.display()))?;

    let page_count = doc.pages().len() as usize;
    if page_count == 0 {
        return Err(format!("PDF '{}' has no pages.", path.display()));
    }
    let clamped_idx = page_index.min(page_count - 1);
    let page = doc
        .pages()
        .get(clamped_idx as i32)
        .map_err(|e| format!("Failed to access PDF page {}: {e}", clamped_idx + 1))?;

    let w_pt = page.width().value.max(1.0);
    let h_pt = page.height().value.max(1.0);
    // Render crisp preview (~150 DPI equivalent, bounded to max_dim px on the longest side)
    let target_cap = (max_dim.clamp(256, 2000)) as f32;
    let scale = (target_cap / w_pt.max(h_pt)).min(2.2);
    let target_w = ((w_pt * scale).round() as i32).max(16);
    let target_h = ((h_pt * scale).round() as i32).max(16);

    let config = PdfRenderConfig::new()
        .set_target_width(target_w)
        .set_target_height(target_h)
        .set_format(PdfBitmapFormat::BGRA)
        .set_reverse_byte_order(false)
        .clear_before_rendering(true)
        .set_clear_color(PdfColor::WHITE);

    let bitmap = page
        .render_with_config(&config)
        .map_err(|e| format!("Failed to render PDF page {}: {e}", clamped_idx + 1))?;

    let width = bitmap.width() as usize;
    let height = bitmap.height() as usize;
    let bgra = normalize_bgra_stride(&bitmap.as_raw_bytes(), width, height)?;

    Ok(Some(RenderedPdfPage {
        bgra,
        width: width as u32,
        height: height as u32,
        page_index: clamped_idx,
        page_count,
    }))
}

/// Extracts per-page `[P.N]` plain text using embedded `pdfium.dll` as a fallback for
/// CID Japanese fonts or PDFs that `lopdf` cannot decode cleanly.
///
/// Cooperatively shares `PDFIUM_RENDER_LOCK` in small page chunks and yields immediately
/// whenever a preview page render is waiting or `cancel` is set.
pub fn extract_pdf_text_pdfium(path: &Path, cancel: &AtomicBool) -> Result<String, String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(String::new());
    }

    let bytes =
        fs::read(path).map_err(|e| format!("Failed to read PDF '{}': {e}", path.display()))?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(String::new());
    }

    let mut out = String::new();
    let mut total_chars = 0usize;
    let mut next_page: usize = 0;

    loop {
        if cancel.load(Ordering::Relaxed) || total_chars >= MAX_STORED_CHARS {
            break;
        }
        // Yield politely if a UI preview render is waiting for PDFium
        while PREVIEW_RENDER_WAITING.load(Ordering::Acquire) > 0 {
            if cancel.load(Ordering::Relaxed) {
                return Ok(String::new());
            }
            std::thread::sleep(Duration::from_millis(3));
        }

        let _guard = PDFIUM_RENDER_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cancel.load(Ordering::Relaxed) {
            return Ok(String::new());
        }

        let pdfium = init_pdfium()?;
        let doc = pdfium
            .load_pdf_from_byte_slice(&bytes, None)
            .map_err(|e| format!("PDFium open '{}': {e}", path.display()))?;
        let pages = doc.pages();
        let count = pages.len() as usize;

        if next_page >= count {
            break;
        }

        // Process a small chunk of pages (yielding early if a preview render arrives)
        let chunk_start = next_page;
        let chunk_end = (chunk_start + PDFIUM_TEXT_CHUNK_PAGES).min(count);
        for idx in chunk_start..chunk_end {
            if cancel.load(Ordering::Relaxed) || total_chars >= MAX_STORED_CHARS {
                break;
            }
            if let Ok(page) = pages.get(idx as i32)
                && let Ok(text_obj) = page.text()
            {
                let raw = text_obj.all();
                let cleaned = clean_extracted_lines(&raw);
                if !cleaned.is_empty() {
                    if !out.is_empty() {
                        out.push_str("\n\n");
                    }
                    let header = format!("[P.{}]\n", idx + 1);
                    out.push_str(&header);
                    out.push_str(&cleaned);
                    total_chars += header.chars().count() + cleaned.chars().count();
                }
            }
            next_page = idx + 1;
            if next_page < chunk_end && PREVIEW_RENDER_WAITING.load(Ordering::Acquire) > 0 {
                // Release lock early if preview render arrived mid-chunk
                break;
            }
        }

        if next_page >= count {
            break;
        }
    }

    Ok(out)
}

fn clean_extracted_lines(raw: &str) -> String {
    let normalized = if raw.contains('\r') {
        raw.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        raw.to_string()
    };
    let mut lines = Vec::new();
    for line in normalized.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed.to_string());
        }
    }
    lines.join("\n")
}

fn normalize_bgra_stride(raw: &[u8], width: usize, height: usize) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("PDFium rendered an empty bitmap.".into());
    }
    let row_bytes = width * 4;
    let stride = raw.len() / height;
    if stride < row_bytes {
        return Err("PDFium bitmap stride smaller than row width.".into());
    }
    if stride == row_bytes {
        return Ok(raw[..row_bytes * height].to_vec());
    }
    let mut out = Vec::with_capacity(row_bytes * height);
    for y in 0..height {
        let start = y * stride;
        out.extend_from_slice(&raw[start..start + row_bytes]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sample_workspace::create_sample_workspace_in;

    #[test]
    fn renders_multipage_and_scanned_sample_pdfs_to_bgra_with_byte_cache() {
        let dir = tempfile::tempdir().unwrap();
        create_sample_workspace_in(dir.path()).unwrap();
        let cancel = AtomicBool::new(false);
        clear_pdf_bytes_cache();

        let pdf_path = dir.path().join("仕様書_電源設計ガイド.pdf");
        let hits_before = pdf_bytes_cache_hits();

        let multi = render_pdf_page_bgra(&pdf_path, 0, 900, &cancel)
            .unwrap()
            .expect("page 1 rendered");
        assert_eq!(multi.page_count, 2);
        assert_eq!(multi.page_index, 0);
        assert!(multi.width >= 200 && multi.height >= 200);
        assert_eq!(multi.bgra.len(), (multi.width * multi.height * 4) as usize);

        // Flipping to page 2 should hit the in-memory PDF byte LRU cache (no second disk read)
        let page2 = render_pdf_page_bgra(&pdf_path, 1, 900, &cancel)
            .unwrap()
            .expect("page 2 rendered");
        assert_eq!(page2.page_index, 1);
        assert!(
            pdf_bytes_cache_hits() > hits_before,
            "expected PDF byte cache hit on page 2 flip"
        );

        let scanned = render_pdf_page_bgra(
            &dir.path().join("スキャン図面_旧版.pdf"),
            0,
            900,
            &cancel,
        )
        .unwrap()
        .expect("scanned pdf rendered");
        assert_eq!(scanned.page_count, 1);
        assert!(scanned.bgra.iter().any(|&b| b != 255));
    }

    #[test]
    fn pdfium_text_extraction_reads_text_and_respects_cancel() {
        let dir = tempfile::tempdir().unwrap();
        create_sample_workspace_in(dir.path()).unwrap();
        let pdf_path = dir.path().join("仕様書_電源設計ガイド.pdf");

        let cancel = AtomicBool::new(false);
        let text = extract_pdf_text_pdfium(&pdf_path, &cancel).unwrap();
        assert!(text.contains("[P.1]"));
        assert!(text.contains("Power Supply Design Spec"));
        assert!(text.contains("[P.2]"));
        assert!(text.contains("EMC & Noise Mitigation Checklist"));

        let scanned_text =
            extract_pdf_text_pdfium(&dir.path().join("スキャン図面_旧版.pdf"), &cancel).unwrap();
        assert!(scanned_text.trim().is_empty());

        let canceled = AtomicBool::new(true);
        let empty = extract_pdf_text_pdfium(&pdf_path, &canceled).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn respects_cancel_flag_before_rendering() {
        let dir = tempfile::tempdir().unwrap();
        create_sample_workspace_in(dir.path()).unwrap();
        let cancel = AtomicBool::new(true);
        let res = render_pdf_page_bgra(
            &dir.path().join("スキャン図面_旧版.pdf"),
            0,
            600,
            &cancel,
        )
        .unwrap();
        assert!(res.is_none());
    }
}
