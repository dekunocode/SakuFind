use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use image::{Rgba, RgbaImage};
use lopdf::{Dictionary, Object, Stream, dictionary};

use crate::app_meta::APP_NAME;

/// Generates a rich multi-format sample workspace inside `%TEMP%\SakuFind\sample-workspace`
/// (zero bundled assets) so users can experience instant cross-search across PDF, DOCX, XLSX,
/// PPTX, Rust code, Shift-JIS text, Markdown, and PNG diagram within 3 seconds.
pub fn ensure_sample_workspace() -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(APP_NAME).join("sample-workspace");
    create_sample_workspace_in(&dir)?;
    Ok(dir)
}

pub fn create_sample_workspace_in(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir.join("src")).map_err(|e| format!("mkdir src: {e}"))?;
    fs::create_dir_all(dir.join("notes")).map_err(|e| format!("mkdir notes: {e}"))?;
    fs::create_dir_all(dir.join("images")).map_err(|e| format!("mkdir images: {e}"))?;

    write_sample_pdf(&dir.join("仕様書_電源設計ガイド.pdf"))?;
    write_scanned_pdf(&dir.join("スキャン図面_旧版.pdf"))?;
    write_sample_docx(&dir.join("会議議事録_設計レビュー.docx"))?;
    write_sample_xlsx(&dir.join("部品表_BOM.xlsx"))?;
    write_sample_pptx(&dir.join("システム構成スライド.pptx"))?;
    write_sample_code(&dir.join("src").join("power_controller.rs"))?;
    write_sample_markdown(&dir.join("notes").join("README_検索デモ.md"))?;
    write_sample_shift_jis(&dir.join("notes").join("運用手順_ShiftJIS.txt"))?;
    write_sample_png(&dir.join("images").join("circuit_block.png"))?;

    Ok(())
}

fn encode_pdf_utf16be_hex(s: &str) -> Vec<u8> {
    let mut out = vec![0xFE, 0xFF];
    for unit in s.encode_utf16() {
        out.extend_from_slice(&unit.to_be_bytes());
    }
    out
}

fn write_sample_pdf(path: &Path) -> Result<(), String> {
    let mut doc = lopdf::Document::with_version("1.5");
    let pages_id = doc.new_object_id();

    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
    });

    // Page 1: English + UTF-16BE Japanese lines
    let p1_content = lopdf::content::Content {
        operations: vec![
            lopdf::content::Operation::new("BT", vec![]),
            lopdf::content::Operation::new("Tf", vec!["F1".into(), 12.into()]),
            lopdf::content::Operation::new("Td", vec![50.into(), 760.into()]),
            lopdf::content::Operation::new(
                "Tj",
                vec![Object::string_literal("SakuFind Power Supply Design Specification v1.2")],
            ),
            lopdf::content::Operation::new("Td", vec![0.into(), (-20).into()]),
            lopdf::content::Operation::new(
                "Tj",
                vec![Object::String(
                    encode_pdf_utf16be_hex("第1章 電源回路とDC-DCコンバータ設計基準"),
                    lopdf::StringFormat::Hexadecimal,
                )],
            ),
            lopdf::content::Operation::new("Td", vec![0.into(), (-20).into()]),
            lopdf::content::Operation::new(
                "Tj",
                vec![Object::String(
                    encode_pdf_utf16be_hex("入力電圧 24V / 出力 5V 3A リップル電圧 30mV 以下を目標とする。"),
                    lopdf::StringFormat::Hexadecimal,
                )],
            ),
            lopdf::content::Operation::new("ET", vec![]),
        ],
    };
    let p1_stream = doc.add_object(Stream::new(
        Dictionary::new(),
        p1_content.encode().map_err(|e| format!("encode p1: {e}"))?,
    ));
    let page1_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => p1_stream,
        "Resources" => resources_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
    });

    // Page 2: Noise & EMC checklist
    let p2_content = lopdf::content::Content {
        operations: vec![
            lopdf::content::Operation::new("BT", vec![]),
            lopdf::content::Operation::new("Tf", vec!["F1".into(), 12.into()]),
            lopdf::content::Operation::new("Td", vec![50.into(), 760.into()]),
            lopdf::content::Operation::new(
                "Tj",
                vec![Object::String(
                    encode_pdf_utf16be_hex("第2章 ノイズ対策・EMCチェックリスト"),
                    lopdf::StringFormat::Hexadecimal,
                )],
            ),
            lopdf::content::Operation::new("Td", vec![0.into(), (-20).into()]),
            lopdf::content::Operation::new(
                "Tj",
                vec![Object::String(
                    encode_pdf_utf16be_hex("グランドプレーン分割を避け、コモンモードチョークを配置すること。"),
                    lopdf::StringFormat::Hexadecimal,
                )],
            ),
            lopdf::content::Operation::new("ET", vec![]),
        ],
    };
    let p2_stream = doc.add_object(Stream::new(
        Dictionary::new(),
        p2_content.encode().map_err(|e| format!("encode p2: {e}"))?,
    ));
    let page2_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => p2_stream,
        "Resources" => resources_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
    });

    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page1_id.into(), page2_id.into()],
            "Count" => 2,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    doc.save(path).map_err(|e| format!("save sample pdf: {e}"))?;
    Ok(())
}

/// Generates a minimal PDF with graphics-only content (no text layer) to demonstrate
/// the "スキャンPDF（テキストなし）" detection banner.
fn write_scanned_pdf(path: &Path) -> Result<(), String> {
    let mut doc = lopdf::Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let content_stream = doc.add_object(Stream::new(
        Dictionary::new(),
        b"0.2 0.4 0.8 RG 2 w 60 60 475 720 re S".to_vec(),
    ));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_stream,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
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
    doc.save(path)
        .map_err(|e| format!("save scanned pdf: {e}"))?;
    Ok(())
}

fn write_sample_docx(path: &Path) -> Result<(), String> {
    let f = File::create(path).map_err(|e| format!("create docx: {e}"))?;
    let mut z = zip::ZipWriter::new(f);
    let opts = zip::write::SimpleFileOptions::default();

    z.start_file("[Content_Types].xml", opts)
        .map_err(|e| e.to_string())?;
    z.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#,
    )
    .map_err(|e| e.to_string())?;

    z.start_file("word/document.xml", opts)
        .map_err(|e| e.to_string())?;
    z.write_all(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>設計レビュー議事録 — 電源基板 Rev.3</w:t></w:r></w:p>
    <w:p><w:r><w:t>日時: 2026-12-20 / 参加: ハードウェアチーム・ファームウェアチーム</w:t></w:r></w:p>
    <w:p><w:r><w:t>1. 電源回路の過電流保護（OCP）しきい値を 3.5A に設定する。</w:t></w:r></w:p>
    <w:p><w:r><w:t>2. ノイズ対策として入力端にフェライトビーズとコンデンサ 100uF を追加。</w:t></w:r></w:p>
    <w:p><w:r><w:t>3. 次回までに温度上昇試験ログと BOM 見積を確定させる。</w:t></w:r></w:p>
  </w:body>
</w:document>"#
            .as_bytes(),
    )
    .map_err(|e| e.to_string())?;
    z.finish().map_err(|e| e.to_string())?;
    Ok(())
}

fn write_sample_xlsx(path: &Path) -> Result<(), String> {
    let f = File::create(path).map_err(|e| format!("create xlsx: {e}"))?;
    let mut z = zip::ZipWriter::new(f);
    let opts = zip::write::SimpleFileOptions::default();

    z.start_file("xl/workbook.xml", opts)
        .map_err(|e| e.to_string())?;
    z.write_all(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="電源部品" sheetId="1" r:id="rId1"/>
    <sheet name="コスト見積" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#
            .as_bytes(),
    )
    .map_err(|e| e.to_string())?;

    z.start_file("xl/_rels/workbook.xml.rels", opts)
        .map_err(|e| e.to_string())?;
    z.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Target="worksheets/sheet2.xml"/>
</Relationships>"#,
    )
    .map_err(|e| e.to_string())?;

    z.start_file("xl/sharedStrings.xml", opts)
        .map_err(|e| e.to_string())?;
    z.write_all(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <si><t>品番</t></si>
  <si><t>名称</t></si>
  <si><t>定格・備考</t></si>
  <si><t>U1</t></si>
  <si><t>DC-DCコンバータ IC</t></si>
  <si><t>24V入力 5V/3A 電源回路メイン</t></si>
  <si><t>C101</t></si>
  <si><t>電解コンデンサ 100uF</t></si>
  <si><t>低ESR ノイズ対策用</t></si>
  <si><t>試作ロット 10枚 合計 48,500円</t></si>
</sst>"#
            .as_bytes(),
    )
    .map_err(|e| e.to_string())?;

    z.start_file("xl/worksheets/sheet1.xml", opts)
        .map_err(|e| e.to_string())?;
    z.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c><c r="C1" t="s"><v>2</v></c></row>
    <row r="2"><c r="A2" t="s"><v>3</v></c><c r="B2" t="s"><v>4</v></c><c r="C2" t="s"><v>5</v></c></row>
    <row r="3"><c r="A3" t="s"><v>6</v></c><c r="B3" t="s"><v>7</v></c><c r="C3" t="s"><v>8</v></c></row>
  </sheetData>
</worksheet>"#,
    )
    .map_err(|e| e.to_string())?;

    z.start_file("xl/worksheets/sheet2.xml", opts)
        .map_err(|e| e.to_string())?;
    z.write_all(
        br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>9</v></c></row>
  </sheetData>
</worksheet>"#,
    )
    .map_err(|e| e.to_string())?;

    z.finish().map_err(|e| e.to_string())?;
    Ok(())
}

fn write_sample_pptx(path: &Path) -> Result<(), String> {
    let f = File::create(path).map_err(|e| format!("create pptx: {e}"))?;
    let mut z = zip::ZipWriter::new(f);
    let opts = zip::write::SimpleFileOptions::default();

    z.start_file("ppt/slides/slide1.xml", opts)
        .map_err(|e| e.to_string())?;
    z.write_all(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree><p:sp><p:txBody>
    <a:p><a:r><a:t>次世代コントローラ システム構成</a:t></a:r></a:p>
    <a:p><a:r><a:t>電源回路・MCU・CAN 通信インターフェースを単一基板へ統合</a:t></a:r></a:p>
  </p:txBody></p:sp></p:spTree></p:cSld>
</p:sld>"#
            .as_bytes(),
    )
    .map_err(|e| e.to_string())?;

    z.start_file("ppt/slides/slide2.xml", opts)
        .map_err(|e| e.to_string())?;
    z.write_all(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
       xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree><p:sp><p:txBody>
    <a:p><a:r><a:t>検証スケジュールと EMC ノイズ対策マイルストーン</a:t></a:r></a:p>
    <a:p><a:r><a:t>SakuFind による設計仕様書・BOM・ソースコードの一元検索</a:t></a:r></a:p>
  </p:txBody></p:sp></p:spTree></p:cSld>
</p:sld>"#
            .as_bytes(),
    )
    .map_err(|e| e.to_string())?;

    z.finish().map_err(|e| e.to_string())?;
    Ok(())
}

fn write_sample_code(path: &Path) -> Result<(), String> {
    let src = r#"//! 電源回路監視ファームウェア (サンプルコード)
//! 過電流保護 (OCP) および DC-DC 出力電圧ログ監視を行います。

pub const TARGET_VOLTAGE_MV: u32 = 5000;
pub const OCP_LIMIT_MA: u32 = 3500;

pub struct PowerTelemetry {
    pub input_mv: u32,
    pub output_mv: u32,
    pub current_ma: u32,
}

pub fn check_safety(t: &PowerTelemetry) -> Result<(), &'static str> {
    if t.current_ma > OCP_LIMIT_MA {
        return Err("過電流保護トリップ: ノイズ対策と負荷短絡を確認してください");
    }
    if t.output_mv < 4750 || t.output_mv > 5250 {
        return Err("DC-DC 出力電圧が許容範囲外です");
    }
    Ok(())
}
"#;
    fs::write(path, src).map_err(|e| format!("write code: {e}"))
}

fn write_sample_markdown(path: &Path) -> Result<(), String> {
    let md = r#"# SakuFind サンプルワークスペース

このフォルダには、横断検索を 3 秒で試せるサンプルファイルが含まれています。

## おすすめ検索キーワード
- `電源回路` — PDF・docx・xlsx・pptx・Rust コードを横断ヒット
- `ノイズ対策` — PDF (P.2)・議事録・BOM・コードのハイライト確認
- `ext:xlsx 100uF` — 拡張子フィルタ付き検索
- `電源 -旧版` — 除外キーワード (`-語`) のテスト
- `circuit` — 画像ファイル検索＋右ペインサムネイル表示
"#;
    fs::write(path, md).map_err(|e| format!("write md: {e}"))
}

fn write_sample_shift_jis(path: &Path) -> Result<(), String> {
    let text = "【運用手順メモ (Shift-JIS エンコーディング)】\r\n\
                検査治具の起動前に、電源回路の入力 24V と GND 導通を確認すること。\r\n\
                異常発熱やノイズ対策部品の未実装がないか目視チェックを実施する。\r\n";
    let (encoded, _, _) = encoding_rs::SHIFT_JIS.encode(text);
    fs::write(path, &*encoded).map_err(|e| format!("write sjis: {e}"))
}

fn write_sample_png(path: &Path) -> Result<(), String> {
    let (w, h) = (520u32, 300u32);
    let mut img = RgbaImage::from_pixel(w, h, Rgba([18, 24, 38, 255]));

    // Subtle engineering grid
    for y in (0..h).step_by(20) {
        for x in 0..w {
            img.put_pixel(x, y, Rgba([28, 37, 56, 255]));
        }
    }
    for x in (0..w).step_by(20) {
        for y in 0..h {
            img.put_pixel(x, y, Rgba([28, 37, 56, 255]));
        }
    }

    let draw_box = |img: &mut RgbaImage,
                    x0: u32,
                    y0: u32,
                    bw: u32,
                    bh: u32,
                    fill: Rgba<u8>,
                    border: Rgba<u8>| {
        for y in y0..(y0 + bh).min(h) {
            for x in x0..(x0 + bw).min(w) {
                let is_border = x < x0 + 2 || x >= x0 + bw - 2 || y < y0 + 2 || y >= y0 + bh - 2;
                img.put_pixel(x, y, if is_border { border } else { fill });
            }
        }
    };

    // Connecting signal traces
    for x in 130..205 {
        for dy in 0..4 {
            img.put_pixel(x, 138 + dy, Rgba([56, 189, 248, 255]));
        }
    }
    for x in 325..385 {
        for dy in 0..4 {
            img.put_pixel(x, 118 + dy, Rgba([52, 211, 153, 255]));
            img.put_pixel(x, 168 + dy, Rgba([251, 191, 36, 255]));
        }
    }

    // 3 functional blocks (24V Input -> DC-DC 5V/3A -> MCU + OCP)
    draw_box(
        &mut img,
        30,
        95,
        105,
        90,
        Rgba([30, 58, 138, 255]),
        Rgba([96, 165, 250, 255]),
    );
    draw_box(
        &mut img,
        200,
        85,
        130,
        110,
        Rgba([14, 116, 144, 255]),
        Rgba([56, 189, 248, 255]),
    );
    draw_box(
        &mut img,
        380,
        70,
        110,
        75,
        Rgba([6, 95, 70, 255]),
        Rgba([52, 211, 153, 255]),
    );
    draw_box(
        &mut img,
        380,
        160,
        110,
        75,
        Rgba([120, 53, 15, 255]),
        Rgba([251, 191, 36, 255]),
    );

    img.save(path).map_err(|e| format!("save png: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::extract::extract_document;
    use crate::core::index_db::IndexDb;
    use crate::core::search::parse_query;
    use crate::core::types::{DateFilter, FileKind, SearchScope, SizeFilter};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn sample_workspace_extracts_all_formats_and_searches_japanese() {
        let dir = tempfile::tempdir().unwrap();
        create_sample_workspace_in(dir.path()).unwrap();

        let pdf = extract_document(&dir.path().join("仕様書_電源設計ガイド.pdf")).unwrap();
        assert!(!pdf.is_scanned_pdf);
        assert!(pdf.text.contains("[P.1]"));
        assert!(pdf.text.contains("電源回路"));
        assert!(pdf.text.contains("[P.2]"));
        assert!(pdf.text.contains("ノイズ対策"));

        let scanned = extract_document(&dir.path().join("スキャン図面_旧版.pdf")).unwrap();
        assert!(scanned.is_scanned_pdf);

        let sjis = extract_document(&dir.path().join("notes/運用手順_ShiftJIS.txt")).unwrap();
        assert!(sjis.text.contains("Shift-JIS"));
        assert!(sjis.text.contains("電源回路"));

        // Index entire sample workspace and verify cross-format Japanese search
        let db_dir = tempfile::tempdir().unwrap();
        let mut db = IndexDb::open(&db_dir.path().join("sample.db")).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let summary = db.sync_folder(dir.path(), true, &cancel).unwrap();
        assert_eq!(summary.scanned, 9);
        assert!(summary.extracted >= 7);

        let q = parse_query(
            "電源回路",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits = db
            .search_content(&[dir.path().to_path_buf()], &q, &cancel, 50)
            .unwrap();
        // Should hit PDF, DOCX, XLSX, PPTX, RS, MD, Shift-JIS TXT (>= 6 docs)
        assert!(
            hits.len() >= 6,
            "expected >= 6 cross-format hits for '電源回路', got {}",
            hits.len()
        );
    }
}
