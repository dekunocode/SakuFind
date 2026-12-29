use std::env;
use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::PathBuf;

use flate2::Compression;
use flate2::write::ZlibEncoder;

fn main() {
    #[cfg(target_os = "windows")]
    {
        println!("cargo:rerun-if-changed=resources/app.rc");
        println!("cargo:rerun-if-changed=resources/sakufind.ico");
        println!("cargo:rerun-if-changed=native/pdfium.dll");
        println!("cargo:rerun-if-env-changed=CARGO_FEATURE_OFFLINE");

        let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));

        let rc_path = if env::var("CARGO_FEATURE_OFFLINE").is_ok() {
            let rc_src = std::fs::read_to_string("resources/app.rc")
                .expect("failed to read resources/app.rc");
            let patched = rc_src
                .replace(
                    "VALUE \"CompanyName\", \"deku\"",
                    "VALUE \"CompanyName\", \"Local Tools\"",
                )
                .replace(
                    "VALUE \"LegalCopyright\", \"Copyright (c) 2026 deku\"",
                    "VALUE \"LegalCopyright\", \"MIT License\"",
                )
                .replace(
                    "VALUE \"ProductName\", \"SakuFind\"",
                    "VALUE \"ProductName\", \"なんでも検索くん\"",
                )
                .replace(
                    "VALUE \"FileDescription\", \"SakuFind - ローカル爆速ファイル＆文書横断検索\"",
                    "VALUE \"FileDescription\", \"なんでも検索くん - ローカル爆速ファイル＆文書横断検索\"",
                )
                .replace(
                    "VALUE \"InternalName\", \"sakufind.exe\"",
                    "VALUE \"InternalName\", \"nandemo-kensaku-kun.exe\"",
                )
                .replace(
                    "VALUE \"OriginalFilename\", \"sakufind.exe\"",
                    "VALUE \"OriginalFilename\", \"nandemo-kensaku-kun.exe\"",
                )
                .replace("1 ICON \"sakufind.ico\"", "1 ICON \"app.ico\"");
            assert!(
                patched.contains("VALUE \"CompanyName\", \"Local Tools\""),
                "failed to patch CompanyName in offline app.rc"
            );
            assert!(
                patched.contains("VALUE \"ProductName\", \"なんでも検索くん\""),
                "failed to patch ProductName in offline app.rc"
            );
            assert!(
                !patched.to_ascii_lowercase().contains("sakufind"),
                "offline app.rc still contains public name"
            );
            let patched_rc = out_dir.join("app_offline.rc");
            std::fs::write(&patched_rc, patched).expect("failed to write patched app_offline.rc");
            std::fs::copy("resources/sakufind.ico", out_dir.join("app.ico"))
                .expect("failed to copy resources/sakufind.ico to OUT_DIR/app.ico");
            patched_rc
        } else {
            PathBuf::from("resources/app.rc")
        };

        embed_resource::compile(rc_path, embed_resource::NONE)
            .manifest_optional()
            .unwrap();

        // Compress native/pdfium.dll into OUT_DIR/pdfium.dll.zlib for single-exe offline bundling
        let src_dll = PathBuf::from("native/pdfium.dll");
        let dst_zlib = out_dir.join("pdfium.dll.zlib");
        let mut input =
            BufReader::new(File::open(&src_dll).expect("failed to open native/pdfium.dll"));
        let output = File::create(&dst_zlib).expect("failed to create pdfium.dll.zlib");
        let mut encoder = ZlibEncoder::new(BufWriter::new(output), Compression::best());
        std::io::copy(&mut input, &mut encoder).expect("failed to compress native/pdfium.dll");
        encoder.finish().expect("failed to finalize pdfium.dll.zlib");
    }
}
