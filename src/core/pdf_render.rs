use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use flate2::read::ZlibDecoder;
use pdfium_render::prelude::*;
use sha2::{Digest, Sha256};

use crate::app_meta::DATA_DIR_NAME;

static PDFIUM_DLL_ZLIB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/pdfium.dll.zlib"));
static EXTRACTED_DLL_PATH: OnceLock<Result<PathBuf, String>> = OnceLock::new();
/// Serializes PDFium calls so rapid background render cancellations never race inside PDFium.
static PDFIUM_RENDER_LOCK: Mutex<()> = Mutex::new(());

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
/// Checks `cancel` before locking and before rendering so rapid selection changes abort cleanly.
pub fn render_pdf_page_bgra(
    path: &Path,
    page_index: usize,
    max_dim: u32,
    cancel: &AtomicBool,
) -> Result<Option<RenderedPdfPage>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }

    let bytes =
        fs::read(path).map_err(|e| format!("Failed to read PDF '{}': {e}", path.display()))?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }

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
    fn renders_multipage_and_scanned_sample_pdfs_to_bgra() {
        let dir = tempfile::tempdir().unwrap();
        create_sample_workspace_in(dir.path()).unwrap();
        let cancel = AtomicBool::new(false);

        let multi = render_pdf_page_bgra(
            &dir.path().join("仕様書_電源設計ガイド.pdf"),
            0,
            900,
            &cancel,
        )
        .unwrap()
        .expect("page 1 rendered");
        assert_eq!(multi.page_count, 2);
        assert_eq!(multi.page_index, 0);
        assert!(multi.width >= 200 && multi.height >= 200);
        assert_eq!(multi.bgra.len(), (multi.width * multi.height * 4) as usize);

        let page2 = render_pdf_page_bgra(
            &dir.path().join("仕様書_電源設計ガイド.pdf"),
            1,
            900,
            &cancel,
        )
        .unwrap()
        .expect("page 2 rendered");
        assert_eq!(page2.page_index, 1);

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
