use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ignore::WalkBuilder;
use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension, params};

use crate::core::extract::extract_document;
use crate::core::search::{SearchQuery, build_snippet, matches_text_query};
use crate::core::types::{
    FileKind, HitSource, IndexStats, SearchHit, SyncSummary, normalize_path_key, relative_display,
};

pub struct IndexDb {
    conn: Connection,
    db_path: PathBuf,
}

impl IndexDb {
    pub fn open(db_path: &Path) -> Result<Self, String> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create cache dir {}: {e}", parent.display()))?;
        }
        let conn = Connection::open(db_path)
            .map_err(|e| format!("open sqlite {}: {e}", db_path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|e| format!("sqlite busy_timeout: {e}"))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             CREATE TABLE IF NOT EXISTS files (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 root TEXT NOT NULL,
                 path TEXT NOT NULL UNIQUE,
                 display_path TEXT NOT NULL,
                 rel_path TEXT NOT NULL,
                 filename TEXT NOT NULL,
                 ext TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 size INTEGER NOT NULL,
                 mtime_secs INTEGER NOT NULL,
                 is_scanned_pdf INTEGER NOT NULL DEFAULT 0,
                 indexed_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_files_root ON files(root);
             CREATE INDEX IF NOT EXISTS idx_files_kind ON files(kind);
             CREATE TABLE IF NOT EXISTS doc_content (
                 path TEXT PRIMARY KEY,
                 content TEXT NOT NULL
             );
             CREATE VIRTUAL TABLE IF NOT EXISTS doc_fts USING fts5(
                 path UNINDEXED,
                 filename,
                 content,
                 tokenize='trigram'
             );",
        )
        .map_err(|e| format!("init sqlite schema: {e}"))?;

        Ok(Self {
            conn,
            db_path: db_path.to_path_buf(),
        })
    }

    pub fn stats(&self) -> IndexStats {
        let total_files: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize;
        let indexed_docs: usize = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM doc_content WHERE length(content) > 0",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            .max(0) as usize;
        let db_size_bytes = std::fs::metadata(&self.db_path).map_or(0, |m| m.len());

        IndexStats {
            total_files,
            indexed_docs,
            db_size_bytes,
        }
    }

    /// Removes all cached rows belonging to `root`.
    pub fn remove_root(&mut self, root: &Path) -> Result<usize, String> {
        let root_key = normalize_path_key(root);
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("begin tx: {e}"))?;
        let paths: Vec<String> = {
            let mut stmt = tx
                .prepare("SELECT path FROM files WHERE root = ?1")
                .map_err(|e| format!("prepare: {e}"))?;
            let rows = stmt
                .query_map([&root_key], |r| r.get::<_, String>(0))
                .map_err(|e| format!("query: {e}"))?;
            rows.filter_map(Result::ok).collect()
        };
        for p in &paths {
            let _ = tx.execute("DELETE FROM doc_fts WHERE path = ?1", [p]);
            let _ = tx.execute("DELETE FROM doc_content WHERE path = ?1", [p]);
        }
        let deleted = tx
            .execute("DELETE FROM files WHERE root = ?1", [&root_key])
            .map_err(|e| format!("delete root: {e}"))?;
        tx.commit().map_err(|e| format!("commit: {e}"))?;
        Ok(deleted)
    }

    /// Clears the entire cache database.
    pub fn clear_all(&mut self) -> Result<(), String> {
        self.conn
            .execute_batch(
                "DELETE FROM doc_fts;
                 DELETE FROM doc_content;
                 DELETE FROM files;",
            )
            .map_err(|e| format!("clear cache: {e}"))
    }

    /// Retrieves cached extracted text & scanned-PDF flag for instant right-pane preview.
    pub fn get_cached_content(&self, path: &Path) -> Option<(String, bool)> {
        let key = normalize_path_key(path);
        let row: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT COALESCE(c.content, ''), f.is_scanned_pdf
                 FROM files f
                 LEFT JOIN doc_content c ON c.path = f.path
                 WHERE f.path = ?1",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        row.map(|(text, scanned)| (text, scanned != 0))
    }

    /// Incrementally synchronizes `root`: compares `path + mtime + size` against SQLite cache,
    /// extracts only new or modified supported files in parallel via `rayon`, and prunes deleted files.
    pub fn sync_folder(
        &mut self,
        root: &Path,
        respect_gitignore: bool,
        cancel: &Arc<AtomicBool>,
    ) -> Result<SyncSummary, String> {
        if !root.is_dir() {
            return Err(format!("folder not found: {}", root.display()));
        }

        let root_key = normalize_path_key(root);

        // Load existing (path -> (mtime_secs, size)) for this root
        let mut existing: HashMap<String, (i64, u64)> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT path, mtime_secs, size FROM files WHERE root = ?1")
                .map_err(|e| format!("load existing: {e}"))?;
            let rows = stmt
                .query_map([&root_key], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?.max(0) as u64,
                    ))
                })
                .map_err(|e| format!("query existing: {e}"))?;
            for row in rows.flatten() {
                existing.insert(row.0, (row.1, row.2));
            }
        }

        // Parallel walk with `ignore::WalkBuilder`
        let discovered: std::sync::Mutex<Vec<DiscoveredFile>> = std::sync::Mutex::new(Vec::new());
        let cancel_walk = Arc::clone(cancel);
        let root_owned = root.to_path_buf();

        let mut builder = WalkBuilder::new(&root_owned);
        builder
            .hidden(false)
            .git_ignore(respect_gitignore)
            .git_global(respect_gitignore)
            .git_exclude(respect_gitignore)
            .ignore(respect_gitignore)
            .parents(respect_gitignore)
            .filter_entry(|entry| {
                if entry.file_type().is_some_and(|ft| ft.is_dir())
                    && let Some(name) = entry.file_name().to_str()
                {
                    return !matches!(name, ".git" | "node_modules" | "target" | ".svn" | ".hg");
                }
                true
            });

        builder.build_parallel().run(|| {
            let cancel_inner = Arc::clone(&cancel_walk);
            let root_ref = root_owned.clone();
            let discovered_ref = &discovered;
            Box::new(move |entry| {
                if cancel_inner.load(Ordering::Relaxed) {
                    return ignore::WalkState::Quit;
                }
                let Ok(ent) = entry else {
                    return ignore::WalkState::Continue;
                };
                if !ent.file_type().is_some_and(|ft| ft.is_file()) {
                    return ignore::WalkState::Continue;
                }
                let path = ent.into_path();
                let Ok(meta) = std::fs::metadata(&path) else {
                    return ignore::WalkState::Continue;
                };
                let size = meta.len();
                let mtime_secs = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs() as i64);
                let filename = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                let ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let kind = FileKind::from_path(&path);
                let key = normalize_path_key(&path);
                let rel_path = relative_display(&root_ref, &path);

                if let Ok(mut guard) = discovered_ref.lock() {
                    guard.push(DiscoveredFile {
                        key,
                        path,
                        rel_path,
                        filename,
                        ext,
                        kind,
                        size,
                        mtime_secs,
                    });
                }
                ignore::WalkState::Continue
            })
        });

        if cancel.load(Ordering::Relaxed) {
            return Ok(SyncSummary {
                scanned: 0,
                extracted: 0,
                skipped: 0,
                removed: 0,
            });
        }

        let files = discovered.into_inner().unwrap_or_default();
        let scanned = files.len();

        let mut seen_keys: HashSet<String> = HashSet::with_capacity(files.len());
        let mut to_update: Vec<DiscoveredFile> = Vec::new();
        let mut skipped = 0usize;

        for f in files {
            seen_keys.insert(f.key.clone());
            if let Some(&(old_mtime, old_size)) = existing.get(&f.key)
                && old_mtime == f.mtime_secs
                && old_size == f.size
            {
                skipped += 1;
                continue;
            }
            to_update.push(f);
        }

        let removed_keys: Vec<String> = existing
            .keys()
            .filter(|k| !seen_keys.contains(*k))
            .cloned()
            .collect();

        // Parallel extraction for new / modified files
        let extracted_count = AtomicUsize::new(0);
        let extracted_batch: Vec<(DiscoveredFile, String, bool)> = to_update
            .into_par_iter()
            .filter_map(|f| {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                if f.kind.is_content_indexable() {
                    match extract_document(&f.path) {
                        Ok(doc) => {
                            extracted_count.fetch_add(1, Ordering::Relaxed);
                            Some((f, doc.text, doc.is_scanned_pdf))
                        }
                        Err(_) => Some((f, String::new(), false)),
                    }
                } else {
                    Some((f, String::new(), false))
                }
            })
            .collect();

        if cancel.load(Ordering::Relaxed) {
            return Ok(SyncSummary {
                scanned,
                extracted: 0,
                skipped,
                removed: 0,
            });
        }

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);

        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("begin sync tx: {e}"))?;

        let removed = removed_keys.len();
        if !removed_keys.is_empty() {
            let mut del_fts = tx
                .prepare("DELETE FROM doc_fts WHERE path = ?1")
                .map_err(|e| format!("prep del_fts: {e}"))?;
            let mut del_content = tx
                .prepare("DELETE FROM doc_content WHERE path = ?1")
                .map_err(|e| format!("prep del_content: {e}"))?;
            let mut del_file = tx
                .prepare("DELETE FROM files WHERE path = ?1")
                .map_err(|e| format!("prep del_file: {e}"))?;
            for key in &removed_keys {
                let _ = del_fts.execute([key]);
                let _ = del_content.execute([key]);
                let _ = del_file.execute([key]);
            }
        }

        if !extracted_batch.is_empty() {
            let mut upsert_file = tx
                .prepare(
                    "INSERT INTO files (root, path, display_path, rel_path, filename, ext, kind, size, mtime_secs, is_scanned_pdf, indexed_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT(path) DO UPDATE SET
                       root = excluded.root,
                       display_path = excluded.display_path,
                       rel_path = excluded.rel_path,
                       filename = excluded.filename,
                       ext = excluded.ext,
                       kind = excluded.kind,
                       size = excluded.size,
                       mtime_secs = excluded.mtime_secs,
                       is_scanned_pdf = excluded.is_scanned_pdf,
                       indexed_at = excluded.indexed_at",
                )
                .map_err(|e| format!("prep upsert_file: {e}"))?;
            let mut del_fts = tx
                .prepare("DELETE FROM doc_fts WHERE path = ?1")
                .map_err(|e| format!("prep del_fts: {e}"))?;
            let mut ins_fts = tx
                .prepare("INSERT INTO doc_fts (path, filename, content) VALUES (?1, ?2, ?3)")
                .map_err(|e| format!("prep ins_fts: {e}"))?;
            let mut upsert_content = tx
                .prepare(
                    "INSERT INTO doc_content (path, content) VALUES (?1, ?2)
                     ON CONFLICT(path) DO UPDATE SET content = excluded.content",
                )
                .map_err(|e| format!("prep upsert_content: {e}"))?;

            for (f, content, is_scanned_pdf) in &extracted_batch {
                let display_path = f.path.to_string_lossy().to_string();
                let _ = upsert_file.execute(params![
                    root_key,
                    f.key,
                    display_path,
                    f.rel_path,
                    f.filename,
                    f.ext,
                    f.kind.as_db_str(),
                    f.size as i64,
                    f.mtime_secs,
                    i32::from(*is_scanned_pdf),
                    now_secs,
                ]);
                let _ = del_fts.execute([&f.key]);
                if !content.is_empty() {
                    let _ = upsert_content.execute(params![f.key, content]);
                    let _ = ins_fts.execute(params![f.key, f.filename, content]);
                } else {
                    let _ = tx.execute("DELETE FROM doc_content WHERE path = ?1", [&f.key]);
                }
            }
        }

        tx.commit().map_err(|e| format!("commit sync tx: {e}"))?;

        Ok(SyncSummary {
            scanned,
            extracted: extracted_count.load(Ordering::Relaxed),
            skipped,
            removed,
        })
    }

    /// Searches indexed document contents via SQLite FTS5 trigram (with automatic short-token
    /// fallback for 1–2 char Japanese/ASCII terms so queries like `"図"` or `"電源"` always match).
    pub fn search_content(
        &self,
        roots: &[PathBuf],
        query: &SearchQuery,
        cancel: &Arc<AtomicBool>,
        max_results: usize,
    ) -> Result<Vec<SearchHit>, String> {
        if roots.is_empty() || !query.has_text_criteria() {
            return Ok(Vec::new());
        }

        let root_keys: HashSet<String> = roots.iter().map(|r| normalize_path_key(r)).collect();
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);

        // Tokens with >= 3 Unicode scalar values can leverage FTS5 trigram index directly.
        let trigram_terms: Vec<String> = if query.regex.is_some() {
            Vec::new()
        } else {
            query
                .include_terms
                .iter()
                .filter(|t| t.chars().count() >= 3)
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect()
        };

        let mut candidates: Vec<CandidateRow> = Vec::new();

        if !trigram_terms.is_empty() {
            let match_expr = trigram_terms.join(" AND ");
            let sql = "SELECT f.root, f.display_path, f.rel_path, f.filename, f.ext, f.kind,
                              f.size, f.mtime_secs, f.is_scanned_pdf, c.content
                       FROM doc_fts
                       JOIN files f ON f.path = doc_fts.path
                       JOIN doc_content c ON c.path = doc_fts.path
                       WHERE doc_fts MATCH ?1
                       LIMIT ?2";
            let mut stmt = self
                .conn
                .prepare(sql)
                .map_err(|e| format!("prepare fts query: {e}"))?;
            let fetch_limit = (max_results * 6).max(300) as i64;
            let rows = stmt
                .query_map(params![match_expr, fetch_limit], row_to_candidate)
                .map_err(|e| format!("run fts query: {e}"))?;
            for r in rows.flatten() {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(Vec::new());
                }
                candidates.push(r);
            }
        } else {
            // Short terms (1–2 chars, e.g. Japanese 2-kanji words like "電源") or regex mode:
            // filter via SQL LIKE on the first positive token when non-regex, otherwise scan cached docs.
            let first_like = if query.regex.is_none() {
                query.include_terms.first().map(|t| format!("%{}%", escape_like(t)))
            } else {
                None
            };

            if let Some(pattern) = first_like {
                let sql = "SELECT f.root, f.display_path, f.rel_path, f.filename, f.ext, f.kind,
                                  f.size, f.mtime_secs, f.is_scanned_pdf, c.content
                           FROM doc_content c
                           JOIN files f ON f.path = c.path
                           WHERE lower(c.content) LIKE lower(?1) ESCAPE '\\'
                           LIMIT ?2";
                let mut stmt = self
                    .conn
                    .prepare(sql)
                    .map_err(|e| format!("prepare like query: {e}"))?;
                let fetch_limit = (max_results * 6).max(400) as i64;
                let rows = stmt
                    .query_map(params![pattern, fetch_limit], row_to_candidate)
                    .map_err(|e| format!("run like query: {e}"))?;
                for r in rows.flatten() {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(Vec::new());
                    }
                    candidates.push(r);
                }
            } else {
                let sql = "SELECT f.root, f.display_path, f.rel_path, f.filename, f.ext, f.kind,
                                  f.size, f.mtime_secs, f.is_scanned_pdf, c.content
                           FROM doc_content c
                           JOIN files f ON f.path = c.path";
                let mut stmt = self
                    .conn
                    .prepare(sql)
                    .map_err(|e| format!("prepare regex scan: {e}"))?;
                let rows = stmt
                    .query_map([], row_to_candidate)
                    .map_err(|e| format!("run regex scan: {e}"))?;
                for r in rows.flatten() {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(Vec::new());
                    }
                    candidates.push(r);
                }
            }
        }

        let mut hits = Vec::new();
        for c in candidates {
            if cancel.load(Ordering::Relaxed) {
                return Ok(Vec::new());
            }
            if !root_keys.contains(&c.root) {
                continue;
            }
            let kind = FileKind::from_db_str(&c.kind);
            if !query.matches_metadata(kind, &c.ext, c.size, c.mtime_secs, now_secs) {
                continue;
            }
            if !matches_text_query(&c.content, query) {
                continue;
            }
            let snippet = build_snippet(&c.content, query);
            hits.push(SearchHit {
                path: PathBuf::from(c.display_path),
                rel_path: c.rel_path,
                filename: c.filename,
                kind,
                size: c.size,
                mtime_secs: c.mtime_secs,
                source: HitSource::Content,
                snippet,
                is_scanned_pdf: c.is_scanned_pdf,
                score: 60,
            });
            if hits.len() >= max_results {
                break;
            }
        }

        Ok(hits)
    }
}

struct DiscoveredFile {
    key: String,
    path: PathBuf,
    rel_path: String,
    filename: String,
    ext: String,
    kind: FileKind,
    size: u64,
    mtime_secs: i64,
}

struct CandidateRow {
    root: String,
    display_path: String,
    rel_path: String,
    filename: String,
    ext: String,
    kind: String,
    size: u64,
    mtime_secs: i64,
    is_scanned_pdf: bool,
    content: String,
}

fn row_to_candidate(r: &rusqlite::Row<'_>) -> rusqlite::Result<CandidateRow> {
    Ok(CandidateRow {
        root: r.get(0)?,
        display_path: r.get(1)?,
        rel_path: r.get(2)?,
        filename: r.get(3)?,
        ext: r.get(4)?,
        kind: r.get(5)?,
        size: r.get::<_, i64>(6)?.max(0) as u64,
        mtime_secs: r.get(7)?,
        is_scanned_pdf: r.get::<_, i64>(8)? != 0,
        content: r.get(9)?,
    })
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::search::parse_query;
    use crate::core::types::{DateFilter, SearchScope, SizeFilter};

    #[test]
    fn incremental_sync_and_japanese_fts5_trigram_and_short_queries() {
        let work = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test_index.db");

        std::fs::write(
            work.path().join("spec_jp.md"),
            "電源回路の設計ガイド\nマイコン基板のノイズ対策について記述します。",
        )
        .unwrap();
        std::fs::write(
            work.path().join("engine.rs"),
            "fn run_search() { println!(\"SakuFind blazing fast\"); }",
        )
        .unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let mut db = IndexDb::open(&db_path).unwrap();

        // First sync extracts both files
        let s1 = db.sync_folder(work.path(), true, &cancel).unwrap();
        assert_eq!(s1.scanned, 2);
        assert_eq!(s1.extracted, 2);
        assert_eq!(s1.skipped, 0);

        // Second sync without changes skips all files (mtime + size unchanged)
        let s2 = db.sync_folder(work.path(), true, &cancel).unwrap();
        assert_eq!(s2.scanned, 2);
        assert_eq!(s2.extracted, 0);
        assert_eq!(s2.skipped, 2);

        // Trigram (3+ chars Japanese) search
        let q_trigram = parse_query(
            "ノイズ対策",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits = db
            .search_content(&[work.path().to_path_buf()], &q_trigram, &cancel, 50)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "spec_jp.md");
        assert!(hits[0].snippet.as_deref().unwrap_or("").contains("ノイズ対策"));

        // Short 2-char Japanese query ("電源") via LIKE fallback
        let q_short = parse_query(
            "電源",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_short = db
            .search_content(&[work.path().to_path_buf()], &q_short, &cancel, 50)
            .unwrap();
        assert_eq!(hits_short.len(), 1);
        assert_eq!(hits_short[0].filename, "spec_jp.md");

        // Exclusion term (-ノイズ) filters out spec_jp.md
        let q_excl = parse_query(
            "電源 -ノイズ",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_excl = db
            .search_content(&[work.path().to_path_buf()], &q_excl, &cancel, 50)
            .unwrap();
        assert!(hits_excl.is_empty());

        // Delete a file and resync -> pruned cleanly
        std::fs::remove_file(work.path().join("engine.rs")).unwrap();
        let s3 = db.sync_folder(work.path(), true, &cancel).unwrap();
        assert_eq!(s3.removed, 1);
        assert_eq!(db.stats().total_files, 1);
    }
}
