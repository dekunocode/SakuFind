use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum FileKind {
    #[default]
    All,
    Pdf,
    Office,
    Code,
    Text,
    Image,
    Other,
}

impl FileKind {
    pub const FILTER_CHIPS: [FileKind; 6] = [
        FileKind::All,
        FileKind::Pdf,
        FileKind::Office,
        FileKind::Code,
        FileKind::Text,
        FileKind::Image,
    ];

    pub fn from_ext(ext: &str) -> Self {
        match ext.to_ascii_lowercase().as_str() {
            "pdf" => Self::Pdf,
            "docx" | "xlsx" | "pptx" => Self::Office,
            "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "c" | "cc" | "cpp"
            | "cxx" | "h" | "hpp" | "cs" | "go" | "java" | "kt" | "kts" | "swift" | "rb"
            | "php" | "sh" | "bash" | "zsh" | "ps1" | "bat" | "cmd" | "sql" | "html" | "htm"
            | "css" | "scss" | "less" | "vue" | "svelte" | "toml" | "yaml" | "yml" | "json"
            | "jsonc" | "xml" | "ini" | "cfg" | "conf" | "cmake" | "gradle" | "v" | "sv"
            | "vhd" | "vhdl" | "kicad_sch" | "kicad_pcb" | "kicad_pro" | "zig" | "lua"
            | "dart" | "r" => Self::Code,
            "txt" | "md" | "markdown" | "rst" | "csv" | "tsv" | "log" | "org" | "tex" | "adoc"
            | "rtf" => Self::Text,
            "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "ico" | "svg" | "dxf" | "tif"
            | "tiff" => Self::Image,
            _ => Self::Other,
        }
    }

    pub fn from_path(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if ext.is_empty()
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
        {
            let lower = name.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "makefile" | "dockerfile" | "cargo.lock" | "justfile" | "cmakelists.txt"
            ) {
                return Self::Code;
            }
            if matches!(lower.as_str(), "readme" | "license" | "changelog") {
                return Self::Text;
            }
        }
        Self::from_ext(ext)
    }

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Pdf => "pdf",
            Self::Office => "office",
            Self::Code => "code",
            Self::Text => "text",
            Self::Image => "image",
            Self::Other => "other",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "pdf" => Self::Pdf,
            "office" => Self::Office,
            "code" => Self::Code,
            "text" => Self::Text,
            "image" => Self::Image,
            _ => Self::Other,
        }
    }

    pub fn badge_label(self) -> &'static str {
        match self {
            Self::All => "ALL",
            Self::Pdf => "PDF",
            Self::Office => "DOC",
            Self::Code => "CODE",
            Self::Text => "TXT",
            Self::Image => "IMG",
            Self::Other => "FILE",
        }
    }

    pub fn is_content_indexable(self) -> bool {
        matches!(self, Self::Pdf | Self::Office | Self::Code | Self::Text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SearchScope {
    #[default]
    All,
    Filename,
    Content,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DateFilter {
    #[default]
    Any,
    Today,
    Last7Days,
    Last30Days,
}

impl DateFilter {
    pub fn cutoff_unix_secs(self, now_secs: i64) -> Option<i64> {
        match self {
            Self::Any => None,
            Self::Today => Some(now_secs - 86_400),
            Self::Last7Days => Some(now_secs - 7 * 86_400),
            Self::Last30Days => Some(now_secs - 30 * 86_400),
        }
    }

    pub fn matches(self, mtime_secs: i64, now_secs: i64) -> bool {
        self.cutoff_unix_secs(now_secs)
            .is_none_or(|cut| mtime_secs >= cut)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SizeFilter {
    #[default]
    Any,
    Under1Mb,
    Mb1To10,
    Over10Mb,
}

impl SizeFilter {
    pub fn matches(self, size_bytes: u64) -> bool {
        const MB: u64 = 1024 * 1024;
        match self {
            Self::Any => true,
            Self::Under1Mb => size_bytes < MB,
            Self::Mb1To10 => (MB..=10 * MB).contains(&size_bytes),
            Self::Over10Mb => size_bytes > 10 * MB,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitSource {
    Filename,
    Content,
    Both,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub path: PathBuf,
    pub rel_path: String,
    pub filename: String,
    pub kind: FileKind,
    pub size: u64,
    pub mtime_secs: i64,
    pub source: HitSource,
    pub snippet: Option<String>,
    pub is_scanned_pdf: bool,
    pub score: i32,
}

#[derive(Debug, Clone, Default)]
pub struct IndexStats {
    pub total_files: usize,
    pub indexed_docs: usize,
    pub db_size_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct SyncSummary {
    pub scanned: usize,
    pub extracted: usize,
    #[cfg_attr(not(test), allow(dead_code))]
    pub skipped: usize,
    #[cfg_attr(not(test), allow(dead_code))]
    pub removed: usize,
}

#[derive(Debug, Clone)]
pub struct ExtractedDoc {
    pub text: String,
    pub is_scanned_pdf: bool,
}

/// Normalizes a filesystem path into a canonical lowercase key on Windows for deduplication and DB keys.
pub fn normalize_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    #[cfg(target_os = "windows")]
    {
        stripped.replace('/', "\\").to_lowercase()
    }
    #[cfg(not(target_os = "windows"))]
    {
        stripped.to_string()
    }
}

/// Computes a display-friendly relative path from `root` to `path`.
pub fn relative_display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Formats a byte size into a compact human-readable string.
pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

/// Formats a Unix timestamp in local time (`YYYY-MM-DD HH:MM`).
pub fn format_mtime(mtime_secs: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(mtime_secs, 0)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "-".to_string())
}
