use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::core::pdf_render::extract_pdf_text_pdfium;
use crate::core::types::{ExtractedDoc, FileKind, is_cloud_only_path};

/// Upper bound on raw bytes read from a single plain-text / source file to avoid OOM on huge logs.
pub const MAX_TEXT_EXTRACT_BYTES: usize = 4 * 1024 * 1024;
/// Upper bound on extracted characters stored per document in FTS5 cache.
pub const MAX_STORED_CHARS: usize = 500_000;

/// Extracts searchable plain text from a supported file (text/code, PDF, docx, xlsx, pptx).
/// Cloud-only placeholder files (e.g. OneDrive Files On-Demand) are safely skipped without
/// triggering hydration.
pub fn extract_document(path: &Path) -> Result<ExtractedDoc, String> {
    let cancel = AtomicBool::new(false);
    extract_document_cancellable(path, &cancel)
}

/// Cancellable variant of `extract_document` (propagates cancel to PDFium fallback extraction).
pub fn extract_document_cancellable(
    path: &Path,
    cancel: &AtomicBool,
) -> Result<ExtractedDoc, String> {
    if cancel.load(Ordering::Relaxed) || is_cloud_only_path(path) {
        return Ok(ExtractedDoc {
            text: String::new(),
            is_scanned_pdf: false,
        });
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let kind = FileKind::from_path(path);

    let mut doc = match ext.as_str() {
        "pdf" => extract_pdf_cancellable(path, cancel)?,
        "docx" => extract_docx(path)?,
        "xlsx" => extract_xlsx(path)?,
        "pptx" => extract_pptx(path)?,
        _ if matches!(kind, FileKind::Code | FileKind::Text) => extract_text_file(path)?,
        "svg" | "dxf" => extract_text_file(path)?,
        _ => ExtractedDoc {
            text: String::new(),
            is_scanned_pdf: false,
        },
    };

    if doc.text.chars().count() > MAX_STORED_CHARS {
        doc.text = doc.text.chars().take(MAX_STORED_CHARS).collect();
    }
    Ok(doc)
}

/// Extracts text from a plain-text or source code file with UTF-8 / UTF-16 / Shift-JIS / EUC-JP auto-detection.
pub fn extract_text_file(path: &Path) -> Result<ExtractedDoc, String> {
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    file.by_ref()
        .take(MAX_TEXT_EXTRACT_BYTES as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;

    let text = decode_text_bytes(&buf);
    Ok(ExtractedDoc {
        text,
        is_scanned_pdf: false,
    })
}

/// Decodes raw bytes with UTF-8 / UTF-16 BOM / Shift-JIS / EUC-JP auto-detection.
/// Returns an empty string if the payload looks like a binary blob.
pub fn decode_text_bytes(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }

    // UTF-8 BOM
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        let s = String::from_utf8_lossy(rest);
        return normalize_newlines(&s);
    }
    // UTF-16 LE BOM
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let (cow, _, _) = encoding_rs::UTF_16LE.decode(rest);
        return normalize_newlines(&cow);
    }
    // UTF-16 BE BOM
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let (cow, _, _) = encoding_rs::UTF_16BE.decode(rest);
        return normalize_newlines(&cow);
    }

    // Heuristic binary detection (NUL byte in initial 8 KiB)
    let probe = &bytes[..bytes.len().min(8192)];
    if probe.contains(&0) {
        return String::new();
    }

    // Strict UTF-8 first
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return normalize_newlines(utf8);
    }

    // Japanese legacy encodings: Shift-JIS (CP932) then EUC-JP
    let (sjis, _, sjis_err) = encoding_rs::SHIFT_JIS.decode(bytes);
    if !sjis_err {
        return normalize_newlines(&sjis);
    }
    let (euc, _, euc_err) = encoding_rs::EUC_JP.decode(bytes);
    if !euc_err {
        return normalize_newlines(&euc);
    }

    // Compare replacement character counts between Shift-JIS and UTF-8 lossy
    let sjis_rep = sjis.chars().filter(|&c| c == '\u{FFFD}').count();
    let utf8_lossy = String::from_utf8_lossy(bytes);
    let utf8_rep = utf8_lossy.chars().filter(|&c| c == '\u{FFFD}').count();
    if sjis_rep <= utf8_rep {
        normalize_newlines(&sjis)
    } else {
        normalize_newlines(&utf8_lossy)
    }
}

fn normalize_newlines(s: &str) -> String {
    if s.contains('\r') {
        s.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        s.to_string()
    }
}

/// PDF text-layer extractor using single-pass `lopdf` decoding with safe fallback to
/// embedded `pdfium.dll` when `lopdf` fails, returns empty, or yields garbled CID/mojibake text.
#[allow(dead_code)]
pub fn extract_pdf(path: &Path) -> Result<ExtractedDoc, String> {
    let cancel = AtomicBool::new(false);
    extract_pdf_cancellable(path, &cancel)
}

pub fn extract_pdf_cancellable(path: &Path, cancel: &AtomicBool) -> Result<ExtractedDoc, String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(ExtractedDoc {
            text: String::new(),
            is_scanned_pdf: false,
        });
    }

    let lopdf_result = extract_pdf_via_lopdf(path, cancel);
    let (lopdf_text, needs_pdfium_fallback) = match lopdf_result {
        Ok((text, saw_text_ops)) => {
            let empty = text.trim().is_empty();
            let garbled = !empty && looks_like_pdf_mojibake(&text);
            // Fall back to PDFium if lopdf got nothing (could be CID font or Form XObject text)
            // or produced garbled/mojibake glyphs.
            let should_fallback = empty || garbled || (saw_text_ops && text.trim().len() < 4);
            (text, should_fallback)
        }
        Err(_) => (String::new(), true),
    };

    let mut final_text = lopdf_text;
    if needs_pdfium_fallback
        && !cancel.load(Ordering::Relaxed)
        && let Ok(pdfium_text) = extract_pdf_text_pdfium(path, cancel)
        && !pdfium_text.trim().is_empty()
        && (final_text.trim().is_empty()
            || (looks_like_pdf_mojibake(&final_text) && !looks_like_pdf_mojibake(&pdfium_text))
            || pdfium_quality_score(&pdfium_text) > pdfium_quality_score(&final_text))
    {
        final_text = pdfium_text;
    }

    let is_scanned_pdf = final_text.trim().is_empty();
    Ok(ExtractedDoc {
        text: final_text,
        is_scanned_pdf,
    })
}

/// Single-pass `lopdf` extractor: decodes each page content stream at most once (eliminating
/// duplicate `Content::decode` between UTF-16BE detection and fallback operator extraction).
fn extract_pdf_via_lopdf(path: &Path, cancel: &AtomicBool) -> Result<(String, bool), String> {
    let doc =
        lopdf::Document::load(path).map_err(|e| format!("pdf load {}: {e}", path.display()))?;
    let pages = doc.get_pages();
    let mut out = String::new();
    let mut saw_any_text_ops = false;

    for (&page_num, &page_id) in &pages {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let decoded = decode_pdf_page_content(&doc, page_id);
        let (has_utf16be, page_has_text_ops) = decoded
            .as_ref()
            .map(inspect_decoded_content)
            .unwrap_or((false, false));
        saw_any_text_ops |= page_has_text_ops;

        let mut page_text = if has_utf16be {
            decoded
                .as_ref()
                .map(extract_text_from_decoded_content)
                .unwrap_or_default()
        } else {
            doc.extract_text(&[page_num]).unwrap_or_default()
        };

        if (page_text.trim().is_empty() || page_text.contains('\u{FFFD}'))
            && let Some(ref content) = decoded
        {
            let fallback = extract_text_from_decoded_content(content);
            if !fallback.trim().is_empty()
                && (page_text.trim().is_empty()
                    || pdfium_quality_score(&fallback) > pdfium_quality_score(&page_text))
            {
                page_text = fallback;
            }
        }

        let cleaned = clean_pdf_page_text(&page_text);
        if !cleaned.is_empty() {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(&format!("[P.{page_num}]\n{cleaned}"));
        }
    }

    Ok((out, saw_any_text_ops))
}

fn decode_pdf_page_content(
    doc: &lopdf::Document,
    page_id: lopdf::ObjectId,
) -> Option<lopdf::content::Content> {
    let raw = doc.get_page_content(page_id);
    if raw.is_empty() {
        return None;
    }
    lopdf::content::Content::decode(&raw).ok()
}

/// Inspects an already-decoded page content stream once for UTF-16BE strings and text operators.
fn inspect_decoded_content(content: &lopdf::content::Content) -> (bool, bool) {
    let mut has_utf16be = false;
    let mut has_text_ops = false;
    for op in &content.operations {
        if matches!(op.operator.as_str(), "Tj" | "TJ" | "'" | "\"") {
            has_text_ops = true;
            if !has_utf16be {
                has_utf16be = op.operands.iter().any(|obj| match obj {
                    lopdf::Object::String(b, _) => b.starts_with(&[0xFE, 0xFF]),
                    lopdf::Object::Array(arr) => arr.iter().any(|item| {
                        matches!(item, lopdf::Object::String(b, _) if b.starts_with(&[0xFE, 0xFF]))
                    }),
                    _ => false,
                });
            }
        }
    }
    (has_utf16be, has_text_ops)
}

/// Fallback PDF text extraction directly from an already-decoded `Content` stream.
fn extract_text_from_decoded_content(content: &lopdf::content::Content) -> String {
    let mut out = String::new();
    for op in &content.operations {
        match op.operator.as_str() {
            "Tj" | "'" | "\"" => {
                if let Some(obj) = op.operands.last() {
                    append_pdf_string_operand(obj, &mut out);
                }
            }
            "TJ" => {
                if let Some(lopdf::Object::Array(items)) = op.operands.first() {
                    for item in items {
                        append_pdf_string_operand(item, &mut out);
                    }
                }
            }
            "T*" | "Td" | "TD" | "ET" if !out.ends_with('\n') && !out.is_empty() => {
                out.push('\n');
            }
            _ => {}
        }
    }
    out
}

/// Heuristic detector for mojibake / broken CID glyph decoding produced by `lopdf`.
pub(crate) fn looks_like_pdf_mojibake(text: &str) -> bool {
    let mut total = 0usize;
    let mut bad = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        total += 1;
        if ch == '\u{FFFD}'
            || ('\u{E000}'..='\u{F8FF}').contains(&ch)
            || (ch.is_control() && ch != '\t')
        {
            bad += 1;
        }
    }
    if total == 0 {
        return false;
    }
    // Any U+FFFD replacement char or >= 15% PUA/control glyphs indicates decoding corruption
    text.contains('\u{FFFD}') || (bad * 100 / total) >= 15
}

fn pdfium_quality_score(text: &str) -> i64 {
    let mut score = 0i64;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if ch == '\u{FFFD}' || ('\u{E000}'..='\u{F8FF}').contains(&ch) || ch.is_control() {
            score -= 6;
        } else if ch.is_alphanumeric() || is_cjk_or_kana(ch) {
            score += 2;
        } else {
            score += 1;
        }
    }
    score
}

#[inline]
fn is_cjk_or_kana(ch: char) -> bool {
    matches!(
        ch,
        '\u{3040}'..='\u{30FF}' | '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}'
    )
}

fn append_pdf_string_operand(obj: &lopdf::Object, out: &mut String) {
    let lopdf::Object::String(bytes, _) = obj else {
        return;
    };
    if bytes.is_empty() {
        return;
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let u16s: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[hi, lo]| u16::from_be_bytes([hi, lo]))
            .collect();
        out.push_str(&String::from_utf16_lossy(&u16s));
    } else if let Ok(s) = std::str::from_utf8(bytes) {
        out.push_str(s);
    } else {
        let (cow, _, _) = encoding_rs::WINDOWS_1252.decode(bytes);
        out.push_str(&cow);
    }
}

fn clean_pdf_page_text(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in normalize_newlines(raw).lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed.to_string());
        }
    }
    lines.join("\n")
}

/// Pure-Rust `.docx` extractor (ZIP + `word/document.xml` + headers/footers via `roxmltree`).
pub fn extract_docx(path: &Path) -> Result<ExtractedDoc, String> {
    let file = File::open(path).map_err(|e| format!("open docx {}: {e}", path.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("zip docx {}: {e}", path.display()))?;

    let mut targets: Vec<String> = (0..archive.len())
        .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
        .filter(|name| {
            name == "word/document.xml"
                || (name.starts_with("word/header") && name.ends_with(".xml"))
                || (name.starts_with("word/footer") && name.ends_with(".xml"))
        })
        .collect();
    // Ensure document.xml comes first
    targets.sort_by_key(|n| (n != "word/document.xml", n.clone()));

    let mut parts = Vec::new();
    for name in targets {
        if let Some(xml) = read_zip_utf8(&mut archive, &name)
            && let Ok(doc) = roxmltree::Document::parse(&xml)
        {
            let mut paragraphs = Vec::new();
            for node in doc.descendants().filter(|n| n.has_tag_name("p")) {
                let mut para = String::new();
                for desc in node.descendants() {
                    if desc.has_tag_name("t") {
                        if let Some(txt) = desc.text() {
                            para.push_str(txt);
                        }
                    } else if desc.has_tag_name("tab") {
                        para.push('\t');
                    } else if desc.has_tag_name("br") {
                        para.push('\n');
                    }
                }
                let trimmed = para.trim();
                if !trimmed.is_empty() {
                    paragraphs.push(trimmed.to_string());
                }
            }
            if !paragraphs.is_empty() {
                parts.push(paragraphs.join("\n"));
            }
        }
    }

    Ok(ExtractedDoc {
        text: parts.join("\n\n"),
        is_scanned_pdf: false,
    })
}

/// Pure-Rust `.xlsx` extractor (ZIP + `workbook.xml` + `sharedStrings.xml` + worksheets)
/// with `[SheetName]` headers for sheet-aware snippets.
pub fn extract_xlsx(path: &Path) -> Result<ExtractedDoc, String> {
    let file = File::open(path).map_err(|e| format!("open xlsx {}: {e}", path.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("zip xlsx {}: {e}", path.display()))?;

    let shared_strings = parse_xlsx_shared_strings(&mut archive);
    let sheets = resolve_xlsx_sheets(&mut archive);

    let mut sections = Vec::new();
    for (sheet_name, sheet_path) in &sheets {
        let Some(xml) = read_zip_utf8(&mut archive, sheet_path) else {
            continue;
        };
        let Ok(doc) = roxmltree::Document::parse(&xml) else {
            continue;
        };
        let mut rows = Vec::new();
        for row_node in doc.descendants().filter(|n| n.has_tag_name("row")) {
            let mut cells = Vec::new();
            for cell in row_node.children().filter(|n| n.has_tag_name("c")) {
                let cell_type = cell.attribute("t").unwrap_or_default();
                let val = match cell_type {
                    "s" => cell
                        .children()
                        .find(|n| n.has_tag_name("v"))
                        .and_then(|v| v.text())
                        .and_then(|t| t.trim().parse::<usize>().ok())
                        .and_then(|idx| shared_strings.get(idx))
                        .cloned()
                        .unwrap_or_default(),
                    "inlineStr" => {
                        let mut s = String::new();
                        for t in cell.descendants().filter(|n| n.has_tag_name("t")) {
                            if let Some(txt) = t.text() {
                                s.push_str(txt);
                            }
                        }
                        s
                    }
                    _ => cell
                        .children()
                        .find(|n| n.has_tag_name("v"))
                        .and_then(|v| v.text())
                        .unwrap_or_default()
                        .to_string(),
                };
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    cells.push(trimmed.to_string());
                }
            }
            if !cells.is_empty() {
                rows.push(cells.join("\t"));
            }
        }
        if !rows.is_empty() {
            sections.push(format!("[{sheet_name}]\n{}", rows.join("\n")));
        }
    }

    Ok(ExtractedDoc {
        text: sections.join("\n\n"),
        is_scanned_pdf: false,
    })
}

fn parse_xlsx_shared_strings(archive: &mut zip::ZipArchive<File>) -> Vec<String> {
    let Some(xml) = read_zip_utf8(archive, "xl/sharedStrings.xml") else {
        return Vec::new();
    };
    let Ok(doc) = roxmltree::Document::parse(&xml) else {
        return Vec::new();
    };
    doc.descendants()
        .filter(|n| n.has_tag_name("si"))
        .map(|si| {
            let mut s = String::new();
            for t in si.descendants().filter(|n| n.has_tag_name("t")) {
                if let Some(txt) = t.text() {
                    s.push_str(txt);
                }
            }
            s
        })
        .collect()
}

fn resolve_xlsx_sheets(archive: &mut zip::ZipArchive<File>) -> Vec<(String, String)> {
    let mut rel_map: HashMap<String, String> = HashMap::new();
    if let Some(rels_xml) = read_zip_utf8(archive, "xl/_rels/workbook.xml.rels")
        && let Ok(doc) = roxmltree::Document::parse(&rels_xml)
    {
        for rel in doc.descendants().filter(|n| n.has_tag_name("Relationship")) {
            if let (Some(id), Some(target)) = (rel.attribute("Id"), rel.attribute("Target")) {
                let normalized = target.trim_start_matches('/');
                let full = if normalized.starts_with("xl/") {
                    normalized.to_string()
                } else {
                    format!("xl/{normalized}")
                };
                rel_map.insert(id.to_string(), full);
            }
        }
    }

    let mut result = Vec::new();
    if let Some(wb_xml) = read_zip_utf8(archive, "xl/workbook.xml")
        && let Ok(doc) = roxmltree::Document::parse(&wb_xml)
    {
        for (idx, sheet) in doc
            .descendants()
            .filter(|n| n.has_tag_name("sheet"))
            .enumerate()
        {
            let name = sheet
                .attribute("name")
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("Sheet{}", idx + 1));
            let rel_id = sheet
                .attributes()
                .find(|a| a.name() == "id")
                .map(|a| a.value());
            let target = rel_id
                .and_then(|id| rel_map.get(id).cloned())
                .unwrap_or_else(|| format!("xl/worksheets/sheet{}.xml", idx + 1));
            result.push((name, target));
        }
    }

    if result.is_empty() {
        let mut fallback: Vec<(usize, String)> = (0..archive.len())
            .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
            .filter(|n| n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml"))
            .map(|n| (extract_trailing_number(&n), n))
            .collect();
        fallback.sort_by_key(|(num, name)| (*num, name.clone()));
        for (idx, (_, path)) in fallback.into_iter().enumerate() {
            result.push((format!("Sheet{}", idx + 1), path));
        }
    }
    result
}

/// Pure-Rust `.pptx` extractor (ZIP + `ppt/slides/slide*.xml`) with `[Slide N]` markers.
pub fn extract_pptx(path: &Path) -> Result<ExtractedDoc, String> {
    let file = File::open(path).map_err(|e| format!("open pptx {}: {e}", path.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("zip pptx {}: {e}", path.display()))?;

    let mut slides: Vec<(usize, String)> = (0..archive.len())
        .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
        .filter(|name| name.starts_with("ppt/slides/slide") && name.ends_with(".xml"))
        .map(|name| (extract_trailing_number(&name), name))
        .collect();
    slides.sort_by_key(|(num, name)| (*num, name.clone()));

    let mut sections = Vec::new();
    for (idx, (slide_num, name)) in slides.iter().enumerate() {
        let Some(xml) = read_zip_utf8(&mut archive, name) else {
            continue;
        };
        let Ok(doc) = roxmltree::Document::parse(&xml) else {
            continue;
        };
        let mut lines = Vec::new();
        for para in doc.descendants().filter(|n| n.has_tag_name("p")) {
            let mut text = String::new();
            for t in para.descendants().filter(|n| n.has_tag_name("t")) {
                if let Some(s) = t.text() {
                    text.push_str(s);
                }
            }
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                lines.push(trimmed.to_string());
            }
        }
        if !lines.is_empty() {
            let num = if *slide_num > 0 { *slide_num } else { idx + 1 };
            sections.push(format!("[Slide {num}]\n{}", lines.join("\n")));
        }
    }

    Ok(ExtractedDoc {
        text: sections.join("\n\n"),
        is_scanned_pdf: false,
    })
}

fn read_zip_utf8(archive: &mut zip::ZipArchive<File>, name: &str) -> Option<String> {
    let mut entry = archive.by_name(name).ok()?;
    let mut bytes = Vec::new();
    entry
        .by_ref()
        .take(MAX_TEXT_EXTRACT_BYTES as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn extract_trailing_number(name: &str) -> usize {
    let stem = name.rsplit('/').next().unwrap_or(name);
    let digits: String = stem.chars().filter(|c| c.is_ascii_digit()).collect();
    digits.parse::<usize>().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn decodes_utf8_and_shift_jis_and_skips_binary() {
        let utf8 = "電源回路の設計仕様書\r\nLine 2".as_bytes();
        assert_eq!(decode_text_bytes(utf8), "電源回路の設計仕様書\nLine 2");

        let (sjis_bytes, _, _) = encoding_rs::SHIFT_JIS.encode("シフトJIS日本語テスト");
        assert_eq!(decode_text_bytes(&sjis_bytes), "シフトJIS日本語テスト");

        let binary = [0x89u8, 0x50, 0x4E, 0x47, 0x00, 0x00, 0x00, 0x0D];
        assert!(decode_text_bytes(&binary).is_empty());
    }

    #[test]
    fn extracts_docx_xlsx_pptx_and_pdf() {
        let dir = tempfile::tempdir().unwrap();

        // DOCX
        let docx_path = dir.path().join("spec.docx");
        {
            let f = File::create(&docx_path).unwrap();
            let mut z = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("word/document.xml", opts).unwrap();
            z.write_all(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>設計レビュー議事録</w:t></w:r></w:p>
    <w:p><w:r><w:t>マイコン電源ラインの確認</w:t></w:r></w:p>
  </w:body>
</w:document>"#
                    .as_bytes(),
            )
            .unwrap();
            z.finish().unwrap();
        }
        let docx = extract_docx(&docx_path).unwrap();
        assert!(docx.text.contains("設計レビュー議事録"));
        assert!(docx.text.contains("マイコン電源ラインの確認"));

        // XLSX
        let xlsx_path = dir.path().join("bom.xlsx");
        {
            let f = File::create(&xlsx_path).unwrap();
            let mut z = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("xl/workbook.xml", opts).unwrap();
            z.write_all(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="部品リスト" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#
                    .as_bytes(),
            )
            .unwrap();
            z.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            z.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Target="worksheets/sheet1.xml"/>
</Relationships>"#,
            )
            .unwrap();
            z.start_file("xl/sharedStrings.xml", opts).unwrap();
            z.write_all(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <si><t>抵抗器 10kOhm</t></si>
  <si><t>コンデンサ 100uF</t></si>
</sst>"#
                    .as_bytes(),
            )
            .unwrap();
            z.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            z.write_all(
                br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
  </sheetData>
</worksheet>"#,
            )
            .unwrap();
            z.finish().unwrap();
        }
        let xlsx = extract_xlsx(&xlsx_path).unwrap();
        assert!(xlsx.text.contains("[部品リスト]"));
        assert!(xlsx.text.contains("抵抗器 10kOhm"));
        assert!(xlsx.text.contains("コンデンサ 100uF"));

        // PPTX
        let pptx_path = dir.path().join("deck.pptx");
        {
            let f = File::create(&pptx_path).unwrap();
            let mut z = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("ppt/slides/slide1.xml", opts).unwrap();
            z.write_all(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree><p:sp><p:txBody>
    <a:p><a:r><a:t>アーキテクチャ概要</a:t></a:r></a:p>
  </p:txBody></p:sp></p:spTree></p:cSld>
</p:sld>"#
                    .as_bytes(),
            )
            .unwrap();
            z.finish().unwrap();
        }
        let pptx = extract_pptx(&pptx_path).unwrap();
        assert!(pptx.text.contains("[Slide 1]"));
        assert!(pptx.text.contains("アーキテクチャ概要"));
    }

    #[test]
    fn pdf_extract_falls_back_to_pdfium_for_xobject_text_and_detects_mojibake() {
        use lopdf::dictionary;

        assert!(looks_like_pdf_mojibake("broken \u{FFFD} glyph"));
        assert!(looks_like_pdf_mojibake("\u{E001}\u{E002}\u{E003}ab"));
        assert!(!looks_like_pdf_mojibake("[P.1]\n電源回路の設計ガイド 24V"));

        // Build a valid PDF whose text resides inside a Form XObject (`/Fm1 Do`):
        // `lopdf` page-level Tj fallback sees zero text ops on the page stream itself,
        // triggering PDFium fallback which extracts the Form XObject text cleanly.
        let dir = tempfile::tempdir().unwrap();
        let pdf_path = dir.path().join("xobject_fallback.pdf");
        let mut doc = lopdf::Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let xobj_stream = doc.add_object(lopdf::Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
                "Resources" => dictionary! {
                    "Font" => dictionary! { "F1" => font_id },
                },
            },
            b"BT /F1 12 Tf 72 720 Td (PDFIUM_XOBJECT_FALLBACK_OK) Tj ET".to_vec(),
        ));
        let page_stream = doc.add_object(lopdf::Stream::new(
            lopdf::Dictionary::new(),
            b"q /Fm1 Do Q".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => page_stream,
            "Resources" => dictionary! {
                "XObject" => dictionary! { "Fm1" => xobj_stream },
            },
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        });
        doc.objects.insert(
            pages_id,
            lopdf::Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        doc.save(&pdf_path).unwrap();

        let extracted = extract_pdf(&pdf_path).unwrap();
        assert!(!extracted.is_scanned_pdf);
        assert!(
            extracted.text.contains("PDFIUM_XOBJECT_FALLBACK_OK"),
            "expected PDFium fallback text, got: {:?}",
            extracted.text
        );
    }
}
