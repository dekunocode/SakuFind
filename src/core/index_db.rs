use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ignore::WalkBuilder;
use rayon::prelude::*;
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params, params_from_iter};

use crate::core::extract::extract_document;
use crate::core::search::{
    SearchQuery, build_snippet, matches_text_query, merge_hybrid_hits, scan_filenames_parallel,
};
use crate::core::types::{
    FileKind, HitSource, IndexStats, SearchHit, SearchScope, SizeFilter, SyncSummary,
    is_cloud_only_metadata, normalize_path_key, relative_display,
};

/// Current SQLite schema version:
/// - v1 (user_version = 0): standalone `doc_fts` + `doc_content(path, content)`
/// - v2 (user_version = 2): external-content `doc_fts(content='doc_content', content_rowid='id')`
///   with O(1) rowid triggers, `files.has_content`, and optimized indexes.
pub const SCHEMA_VERSION: i64 = 2;

/// Number of files extracted & committed per transaction batch during `sync_folder`.
const SYNC_BATCH_SIZE: usize = 200;

const WRITER_PRAGMAS: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA mmap_size = 268435456;
PRAGMA cache_size = -65536;
PRAGMA temp_store = MEMORY;
";

const READER_PRAGMAS: &str = "
PRAGMA query_only = ON;
PRAGMA mmap_size = 268435456;
PRAGMA cache_size = -65536;
PRAGMA temp_store = MEMORY;
";

const SCHEMA_V2_TABLES_AND_INDEXES: &str = "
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
    has_content INTEGER NOT NULL DEFAULT 0,
    indexed_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_files_root ON files(root);
CREATE INDEX IF NOT EXISTS idx_files_kind ON files(kind);
CREATE INDEX IF NOT EXISTS idx_files_has_content ON files(has_content);
CREATE INDEX IF NOT EXISTS idx_files_root_kind ON files(root, kind);

CREATE TABLE IF NOT EXISTS doc_content (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT NOT NULL UNIQUE,
    filename TEXT NOT NULL,
    content TEXT NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS doc_fts USING fts5(
    filename,
    content,
    content='doc_content',
    content_rowid='id',
    tokenize='trigram'
);
";

const SCHEMA_V2_TRIGGERS: &str = "
CREATE TRIGGER IF NOT EXISTS doc_content_ai AFTER INSERT ON doc_content BEGIN
    INSERT INTO doc_fts(rowid, filename, content) VALUES (new.id, new.filename, new.content);
END;
CREATE TRIGGER IF NOT EXISTS doc_content_ad AFTER DELETE ON doc_content BEGIN
    INSERT INTO doc_fts(doc_fts, rowid, filename, content)
    VALUES('delete', old.id, old.filename, old.content);
END;
CREATE TRIGGER IF NOT EXISTS doc_content_au AFTER UPDATE ON doc_content BEGIN
    INSERT INTO doc_fts(doc_fts, rowid, filename, content)
    VALUES('delete', old.id, old.filename, old.content);
    INSERT INTO doc_fts(rowid, filename, content) VALUES (new.id, new.filename, new.content);
END;
";

pub struct IndexDb {
    conn: Connection,
    db_path: PathBuf,
}

impl IndexDb {
    /// Opens the index database in read-write mode, configures performance PRAGMAs,
    /// and initializes or migrates the schema to v2 safely.
    pub fn open(db_path: &Path) -> Result<Self, String> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create cache dir {}: {e}", parent.display()))?;
        }
        let mut conn = Connection::open(db_path)
            .map_err(|e| format!("open sqlite {}: {e}", db_path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|e| format!("sqlite busy_timeout: {e}"))?;
        conn.execute_batch(WRITER_PRAGMAS)
            .map_err(|e| format!("apply writer pragmas: {e}"))?;

        ensure_schema_v2(&mut conn)?;

        Ok(Self {
            conn,
            db_path: db_path.to_path_buf(),
        })
    }

    /// Opens an already-initialized database in read-only mode (`PRAGMA query_only = ON`)
    /// with large memory-mapped I/O and cache settings for hot repeated searches/previews.
    pub fn open_readonly(db_path: &Path) -> Result<Self, String> {
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("open sqlite readonly {}: {e}", db_path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|e| format!("sqlite readonly busy_timeout: {e}"))?;
        conn.execute_batch(READER_PRAGMAS)
            .map_err(|e| format!("apply reader pragmas: {e}"))?;

        Ok(Self {
            conn,
            db_path: db_path.to_path_buf(),
        })
    }

    /// Fast index statistics using `files` + `idx_files_has_content` (no `doc_content` full scan).
    pub fn stats(&self) -> IndexStats {
        let total_files: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize;
        let indexed_docs: usize = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM files WHERE has_content = 1",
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
    /// Deletions from `doc_content` trigger O(1) rowid-based FTS5 deletions automatically.
    pub fn remove_root(&mut self, root: &Path) -> Result<usize, String> {
        let root_key = normalize_path_key(root);
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("begin tx: {e}"))?;
        tx.execute(
            "DELETE FROM doc_content WHERE path IN (SELECT path FROM files WHERE root = ?1)",
            [&root_key],
        )
        .map_err(|e| format!("delete root content: {e}"))?;
        let deleted = tx
            .execute("DELETE FROM files WHERE root = ?1", [&root_key])
            .map_err(|e| format!("delete root: {e}"))?;
        tx.commit().map_err(|e| format!("commit: {e}"))?;
        Ok(deleted)
    }

    /// Clears the entire cache database using O(1) FTS5 `delete-all`.
    pub fn clear_all(&mut self) -> Result<(), String> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("begin clear tx: {e}"))?;
        tx.execute_batch(
            "DROP TRIGGER IF EXISTS doc_content_ad;
             DELETE FROM doc_content;
             INSERT INTO doc_fts(doc_fts) VALUES('delete-all');
             DELETE FROM files;",
        )
        .map_err(|e| format!("clear cache: {e}"))?;
        tx.execute_batch(SCHEMA_V2_TRIGGERS)
            .map_err(|e| format!("restore triggers after clear: {e}"))?;
        tx.commit().map_err(|e| format!("commit clear tx: {e}"))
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
    /// skips OneDrive cloud-only placeholders without hydrating them, extracts modified files
    /// in parallel via `rayon`, and commits in 200-file batches with cancellation checks.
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

        // Parallel walk with thread-local batching (single mutex lock per worker thread)
        let discovered: Mutex<Vec<DiscoveredFile>> = Mutex::new(Vec::new());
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
            let mut local_batch = LocalDiscoveredBatch {
                local: Vec::new(),
                shared: &discovered,
            };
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
                let meta_res = ent.metadata();
                let path = ent.into_path();
                let Ok(meta) = meta_res.or_else(|_| std::fs::metadata(&path)) else {
                    return ignore::WalkState::Continue;
                };
                let is_cloud_only = is_cloud_only_metadata(&meta);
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

                local_batch.local.push(DiscoveredFile {
                    key,
                    path,
                    rel_path,
                    filename,
                    ext,
                    kind,
                    size,
                    mtime_secs,
                    is_cloud_only,
                });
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

        // Remove deleted files in chunked transactions (O(1) per row via rowid trigger)
        let mut removed = 0usize;
        for del_chunk in removed_keys.chunks(SYNC_BATCH_SIZE) {
            if cancel.load(Ordering::Relaxed) {
                return Ok(SyncSummary {
                    scanned,
                    extracted: 0,
                    skipped,
                    removed,
                });
            }
            let tx = self
                .conn
                .transaction()
                .map_err(|e| format!("begin delete tx: {e}"))?;
            {
                let mut del_content = tx
                    .prepare("DELETE FROM doc_content WHERE path = ?1")
                    .map_err(|e| format!("prep del_content: {e}"))?;
                let mut del_file = tx
                    .prepare("DELETE FROM files WHERE path = ?1")
                    .map_err(|e| format!("prep del_file: {e}"))?;
                for key in del_chunk {
                    let _ = del_content.execute([key]);
                    let _ = del_file.execute([key]);
                    removed += 1;
                }
            }
            tx.commit().map_err(|e| format!("commit delete tx: {e}"))?;
        }

        // Chunked parallel extraction + chunked commits (200 files per batch):
        // keeps memory bounded, allows concurrent WAL reads mid-sync, and preserves progress on cancel.
        let extracted_total = AtomicUsize::new(0);
        for chunk in to_update.chunks(SYNC_BATCH_SIZE) {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let extracted_batch: Vec<(&DiscoveredFile, String, bool)> = chunk
                .par_iter()
                .filter_map(|f| {
                    if cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    if f.is_cloud_only || !f.kind.is_content_indexable() {
                        Some((f, String::new(), false))
                    } else {
                        match extract_document(&f.path) {
                            Ok(doc) => {
                                if !doc.text.is_empty() {
                                    extracted_total.fetch_add(1, Ordering::Relaxed);
                                }
                                Some((f, doc.text, doc.is_scanned_pdf))
                            }
                            Err(_) => Some((f, String::new(), false)),
                        }
                    }
                })
                .collect();

            if extracted_batch.is_empty() || cancel.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                continue;
            }

            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);

            let tx = self
                .conn
                .transaction()
                .map_err(|e| format!("begin sync batch tx: {e}"))?;
            {
                let mut upsert_file = tx
                    .prepare(
                        "INSERT INTO files (root, path, display_path, rel_path, filename, ext, kind, size, mtime_secs, is_scanned_pdf, has_content, indexed_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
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
                           has_content = excluded.has_content,
                           indexed_at = excluded.indexed_at",
                    )
                    .map_err(|e| format!("prep upsert_file: {e}"))?;
                let mut upsert_content = tx
                    .prepare(
                        "INSERT INTO doc_content (path, filename, content) VALUES (?1, ?2, ?3)
                         ON CONFLICT(path) DO UPDATE SET
                           filename = excluded.filename,
                           content = excluded.content",
                    )
                    .map_err(|e| format!("prep upsert_content: {e}"))?;
                let mut del_content = tx
                    .prepare("DELETE FROM doc_content WHERE path = ?1")
                    .map_err(|e| format!("prep del_content: {e}"))?;

                for (f, content, is_scanned_pdf) in &extracted_batch {
                    let has_content = !content.is_empty();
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
                        i32::from(has_content),
                        now_secs,
                    ]);
                    if has_content {
                        let _ = upsert_content.execute(params![f.key, f.filename, content]);
                    } else {
                        let _ = del_content.execute([&f.key]);
                    }
                }
            }
            tx.commit()
                .map_err(|e| format!("commit sync batch tx: {e}"))?;
        }

        Ok(SyncSummary {
            scanned,
            extracted: extracted_total.load(Ordering::Relaxed),
            skipped,
            removed,
        })
    }

    /// Searches indexed document contents via external-content FTS5 trigram with SQL-side
    /// metadata filtering, `bm25()` ranking, and `snippet()` extraction (zero full-body copy
    /// on standard FTS5 queries), with streaming fallback for 1–2 char terms and regex mode.
    pub fn search_content(
        &self,
        roots: &[PathBuf],
        query: &SearchQuery,
        cancel: &Arc<AtomicBool>,
        max_results: usize,
    ) -> Result<Vec<SearchHit>, String> {
        if roots.is_empty() || !query.has_text_criteria() || max_results == 0 {
            return Ok(Vec::new());
        }

        let root_keys: Vec<String> = {
            let mut seen = HashSet::new();
            roots
                .iter()
                .map(|r| normalize_path_key(r))
                .filter(|k| seen.insert(k.clone()))
                .collect()
        };
        if root_keys.is_empty() {
            return Ok(Vec::new());
        }

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);

        // Tokens with >= 3 Unicode scalar values can leverage FTS5 trigram index directly.
        let (trigram_terms, short_terms): (Vec<&String>, Vec<&String>) = if query.regex.is_some() {
            (Vec::new(), Vec::new())
        } else {
            query
                .include_terms
                .iter()
                .partition(|t| t.chars().count() >= 3)
        };

        if !trigram_terms.is_empty() {
            return self.search_content_fts5(
                &root_keys,
                &trigram_terms,
                &short_terms,
                query,
                now_secs,
                cancel,
                max_results,
            );
        }

        if query.regex.is_none() && !short_terms.is_empty() {
            return self.search_content_short_like(
                &root_keys,
                &short_terms,
                query,
                now_secs,
                cancel,
                max_results,
            );
        }

        self.search_content_regex(&root_keys, query, now_secs, cancel, max_results)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_content_fts5(
        &self,
        root_keys: &[String],
        trigram_terms: &[&String],
        short_terms: &[&String],
        query: &SearchQuery,
        now_secs: i64,
        cancel: &Arc<AtomicBool>,
        max_results: usize,
    ) -> Result<Vec<SearchHit>, String> {
        let match_expr = trigram_terms
            .iter()
            .map(|t| format!("content : \"{}\"", t.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" AND ");

        // SQLite's lower() only folds ASCII; verify in Rust only if a residual short/exclude term
        // contains cased non-ASCII letters (e.g. accented Latin). Japanese & ASCII are exact in SQL.
        let needs_unicode_verify = short_terms
            .iter()
            .copied()
            .chain(query.exclude_terms.iter())
            .any(|t| has_cased_non_ascii(t));

        let mut sql = String::from(if needs_unicode_verify {
            "SELECT f.display_path, f.rel_path, f.filename, f.kind,
                    f.size, f.mtime_secs, f.is_scanned_pdf,
                    bm25(doc_fts) AS rank,
                    snippet(doc_fts, 1, '', '', '…', 64) AS snip,
                    c.content
             FROM doc_fts
             JOIN doc_content c ON c.id = doc_fts.rowid
             JOIN files f ON f.path = c.path
             WHERE doc_fts MATCH ?"
        } else {
            "SELECT f.display_path, f.rel_path, f.filename, f.kind,
                    f.size, f.mtime_secs, f.is_scanned_pdf,
                    bm25(doc_fts) AS rank,
                    snippet(doc_fts, 1, '', '', '…', 64) AS snip
             FROM doc_fts
             JOIN doc_content c ON c.id = doc_fts.rowid
             JOIN files f ON f.path = c.path
             WHERE doc_fts MATCH ?"
        });

        let mut params_vec: Vec<Value> = vec![Value::Text(match_expr)];
        append_metadata_where(&mut sql, &mut params_vec, root_keys, query, now_secs);

        if !needs_unicode_verify {
            for t in short_terms {
                sql.push_str(" AND lower(c.content) LIKE lower(?) ESCAPE '\\'");
                params_vec.push(Value::Text(format!("%{}%", escape_like(t))));
            }
            for ex in &query.exclude_terms {
                sql.push_str(" AND lower(c.content) NOT LIKE lower(?) ESCAPE '\\'");
                params_vec.push(Value::Text(format!("%{}%", escape_like(ex))));
            }
        }

        sql.push_str(" ORDER BY rank ASC LIMIT ?");
        let sql_limit = if needs_unicode_verify {
            (max_results * 4).max(200) as i64
        } else {
            max_results as i64
        };
        params_vec.push(Value::Integer(sql_limit));

        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("prepare fts5 query: {e}"))?;

        let mut hits = Vec::new();
        let mut rows = stmt
            .query(params_from_iter(params_vec))
            .map_err(|e| format!("run fts5 query: {e}"))?;

        while let Some(row) = rows
            .next()
            .map_err(|e| format!("step fts5 query: {e}"))?
        {
            if cancel.load(Ordering::Relaxed) {
                return Ok(Vec::new());
            }
            if needs_unicode_verify {
                let content: String = row.get(9).unwrap_or_default();
                if !matches_text_query(&content, query) {
                    continue;
                }
            }

            let display_path: String = row.get(0).unwrap_or_default();
            let rel_path: String = row.get(1).unwrap_or_default();
            let filename: String = row.get(2).unwrap_or_default();
            let kind_str: String = row.get(3).unwrap_or_default();
            let size = row.get::<_, i64>(4).unwrap_or(0).max(0) as u64;
            let mtime_secs: i64 = row.get(5).unwrap_or(0);
            let is_scanned_pdf = row.get::<_, i64>(6).unwrap_or(0) != 0;
            let rank: f64 = row.get(7).unwrap_or(0.0);
            let raw_snip: String = row.get(8).unwrap_or_default();

            let snippet = clean_fts_snippet(&raw_snip);
            let score = bm25_to_score(rank);

            hits.push(SearchHit::new(
                PathBuf::from(display_path),
                rel_path,
                filename,
                FileKind::from_db_str(&kind_str),
                size,
                mtime_secs,
                HitSource::Content,
                snippet,
                is_scanned_pdf,
                score,
            ));
            if hits.len() >= max_results {
                break;
            }
        }

        Ok(hits)
    }

    fn search_content_short_like(
        &self,
        root_keys: &[String],
        short_terms: &[&String],
        query: &SearchQuery,
        now_secs: i64,
        cancel: &Arc<AtomicBool>,
        max_results: usize,
    ) -> Result<Vec<SearchHit>, String> {
        let needs_unicode_verify = short_terms
            .iter()
            .copied()
            .chain(query.exclude_terms.iter())
            .any(|t| has_cased_non_ascii(t));

        let mut sql = String::from(
            "SELECT f.display_path, f.rel_path, f.filename, f.kind,
                    f.size, f.mtime_secs, f.is_scanned_pdf, c.content
             FROM doc_content c
             JOIN files f ON f.path = c.path
             WHERE 1=1",
        );
        let mut params_vec: Vec<Value> = Vec::new();
        append_metadata_where(&mut sql, &mut params_vec, root_keys, query, now_secs);

        if !needs_unicode_verify {
            for t in short_terms {
                sql.push_str(" AND lower(c.content) LIKE lower(?) ESCAPE '\\'");
                params_vec.push(Value::Text(format!("%{}%", escape_like(t))));
            }
            for ex in &query.exclude_terms {
                sql.push_str(" AND lower(c.content) NOT LIKE lower(?) ESCAPE '\\'");
                params_vec.push(Value::Text(format!("%{}%", escape_like(ex))));
            }
        }

        sql.push_str(" ORDER BY f.mtime_secs DESC");
        if !needs_unicode_verify {
            sql.push_str(" LIMIT ?");
            params_vec.push(Value::Integer(max_results as i64));
        }

        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("prepare like query: {e}"))?;
        let mut rows = stmt
            .query(params_from_iter(params_vec))
            .map_err(|e| format!("run like query: {e}"))?;

        let mut hits = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("step like query: {e}"))?
        {
            if cancel.load(Ordering::Relaxed) {
                return Ok(Vec::new());
            }
            let content: String = row.get(7).unwrap_or_default();
            if needs_unicode_verify && !matches_text_query(&content, query) {
                continue;
            }
            let snippet = build_snippet(&content, query);
            let display_path: String = row.get(0).unwrap_or_default();
            let rel_path: String = row.get(1).unwrap_or_default();
            let filename: String = row.get(2).unwrap_or_default();
            let kind_str: String = row.get(3).unwrap_or_default();
            let size = row.get::<_, i64>(4).unwrap_or(0).max(0) as u64;
            let mtime_secs: i64 = row.get(5).unwrap_or(0);
            let is_scanned_pdf = row.get::<_, i64>(6).unwrap_or(0) != 0;

            hits.push(SearchHit::new(
                PathBuf::from(display_path),
                rel_path,
                filename,
                FileKind::from_db_str(&kind_str),
                size,
                mtime_secs,
                HitSource::Content,
                snippet,
                is_scanned_pdf,
                60,
            ));
            if hits.len() >= max_results {
                break;
            }
        }
        Ok(hits)
    }

    fn search_content_regex(
        &self,
        root_keys: &[String],
        query: &SearchQuery,
        now_secs: i64,
        cancel: &Arc<AtomicBool>,
        max_results: usize,
    ) -> Result<Vec<SearchHit>, String> {
        let mut sql = String::from(
            "SELECT f.display_path, f.rel_path, f.filename, f.kind,
                    f.size, f.mtime_secs, f.is_scanned_pdf, c.content
             FROM doc_content c
             JOIN files f ON f.path = c.path
             WHERE 1=1",
        );
        let mut params_vec: Vec<Value> = Vec::new();
        append_metadata_where(&mut sql, &mut params_vec, root_keys, query, now_secs);
        sql.push_str(" ORDER BY f.mtime_secs DESC");

        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("prepare regex query: {e}"))?;
        let mut rows = stmt
            .query(params_from_iter(params_vec))
            .map_err(|e| format!("run regex query: {e}"))?;

        let mut hits = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("step regex query: {e}"))?
        {
            if cancel.load(Ordering::Relaxed) {
                return Ok(Vec::new());
            }
            let content: String = row.get(7).unwrap_or_default();
            if !matches_text_query(&content, query) {
                continue;
            }
            let snippet = build_snippet(&content, query);
            let display_path: String = row.get(0).unwrap_or_default();
            let rel_path: String = row.get(1).unwrap_or_default();
            let filename: String = row.get(2).unwrap_or_default();
            let kind_str: String = row.get(3).unwrap_or_default();
            let size = row.get::<_, i64>(4).unwrap_or(0).max(0) as u64;
            let mtime_secs: i64 = row.get(5).unwrap_or(0);
            let is_scanned_pdf = row.get::<_, i64>(6).unwrap_or(0) != 0;

            hits.push(SearchHit::new(
                PathBuf::from(display_path),
                rel_path,
                filename,
                FileKind::from_db_str(&kind_str),
                size,
                mtime_secs,
                HitSource::Content,
                snippet,
                is_scanned_pdf,
                60,
            ));
            if hits.len() >= max_results {
                break;
            }
        }
        Ok(hits)
    }
}

/// Initializes a brand-new v2 schema or safely migrates a v1 database to v2 external-content FTS5.
/// If a legacy database is corrupted or partially migrated, falls back to clean v2 rebuild so the
/// application never crashes on startup.
fn ensure_schema_v2(conn: &mut Connection) -> Result<(), String> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);
    if version >= SCHEMA_VERSION {
        // Ensure tables/triggers exist defensively (fast IF NOT EXISTS checks)
        conn.execute_batch(SCHEMA_V2_TABLES_AND_INDEXES)
            .map_err(|e| format!("verify v2 schema: {e}"))?;
        conn.execute_batch(SCHEMA_V2_TRIGGERS)
            .map_err(|e| format!("verify v2 triggers: {e}"))?;
        return Ok(());
    }

    let has_legacy_content: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='doc_content')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        != 0;
    let has_legacy_files: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='files')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        != 0;

    if !has_legacy_content && !has_legacy_files {
        // Fresh database
        let tx = conn
            .transaction()
            .map_err(|e| format!("begin init tx: {e}"))?;
        tx.execute_batch(SCHEMA_V2_TABLES_AND_INDEXES)
            .map_err(|e| format!("init v2 tables: {e}"))?;
        tx.execute_batch(SCHEMA_V2_TRIGGERS)
            .map_err(|e| format!("init v2 triggers: {e}"))?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)
            .map_err(|e| format!("set user_version: {e}"))?;
        tx.commit().map_err(|e| format!("commit init tx: {e}"))?;
        return Ok(());
    }

    // Attempt lossless v1 -> v2 migration; if anything fails, cleanly rebuild empty v2 schema.
    if migrate_v1_to_v2(conn).is_ok() {
        // Reclaim space freed by removing standalone doc_fts duplicate text
        let _ = conn.execute_batch("VACUUM;");
        return Ok(());
    }

    recreate_fresh_v2(conn)
}

fn migrate_v1_to_v2(conn: &mut Connection) -> Result<(), String> {
    let files_has_has_content = table_has_column(conn, "files", "has_content");
    let content_has_id = table_has_column(conn, "doc_content", "id");

    let tx = conn
        .transaction()
        .map_err(|e| format!("begin migrate tx: {e}"))?;

    tx.execute_batch(
        "DROP TRIGGER IF EXISTS doc_content_ai;
         DROP TRIGGER IF EXISTS doc_content_ad;
         DROP TRIGGER IF EXISTS doc_content_au;
         DROP TABLE IF EXISTS doc_fts;
         DROP TABLE IF EXISTS doc_content_v1_tmp;",
    )
    .map_err(|e| format!("drop legacy fts: {e}"))?;

    if !files_has_has_content {
        tx.execute(
            "ALTER TABLE files ADD COLUMN has_content INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|e| format!("add has_content col: {e}"))?;
    }

    if !content_has_id {
        tx.execute("ALTER TABLE doc_content RENAME TO doc_content_v1_tmp", [])
            .map_err(|e| format!("rename v1 doc_content: {e}"))?;
        tx.execute_batch(SCHEMA_V2_TABLES_AND_INDEXES)
            .map_err(|e| format!("create v2 tables during migrate: {e}"))?;
        tx.execute(
            "INSERT OR IGNORE INTO doc_content (path, filename, content)
             SELECT c.path, COALESCE(f.filename, ''), c.content
             FROM doc_content_v1_tmp c
             LEFT JOIN files f ON f.path = c.path
             WHERE length(c.content) > 0",
            [],
        )
        .map_err(|e| format!("copy v1 content: {e}"))?;
        tx.execute("DROP TABLE doc_content_v1_tmp", [])
            .map_err(|e| format!("drop v1 tmp: {e}"))?;
    } else {
        tx.execute_batch(SCHEMA_V2_TABLES_AND_INDEXES)
            .map_err(|e| format!("ensure v2 tables during migrate: {e}"))?;
    }

    tx.execute(
        "UPDATE files SET has_content = CASE
            WHEN EXISTS (SELECT 1 FROM doc_content c WHERE c.path = files.path AND length(c.content) > 0)
            THEN 1 ELSE 0 END",
        [],
    )
    .map_err(|e| format!("backfill has_content: {e}"))?;

    tx.execute("INSERT INTO doc_fts(doc_fts) VALUES('rebuild')", [])
        .map_err(|e| format!("rebuild fts5: {e}"))?;
    tx.execute_batch(SCHEMA_V2_TRIGGERS)
        .map_err(|e| format!("create v2 triggers: {e}"))?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(|e| format!("set migrated user_version: {e}"))?;
    tx.commit()
        .map_err(|e| format!("commit migrate tx: {e}"))?;
    Ok(())
}

fn recreate_fresh_v2(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|e| format!("begin recreate tx: {e}"))?;
    tx.execute_batch(
        "DROP TRIGGER IF EXISTS doc_content_ai;
         DROP TRIGGER IF EXISTS doc_content_ad;
         DROP TRIGGER IF EXISTS doc_content_au;
         DROP TABLE IF EXISTS doc_fts;
         DROP TABLE IF EXISTS doc_content_v1_tmp;
         DROP TABLE IF EXISTS doc_content;
         DROP TABLE IF EXISTS files;",
    )
    .map_err(|e| format!("drop corrupt schema: {e}"))?;
    tx.execute_batch(SCHEMA_V2_TABLES_AND_INDEXES)
        .map_err(|e| format!("create fresh v2 tables: {e}"))?;
    tx.execute_batch(SCHEMA_V2_TRIGGERS)
        .map_err(|e| format!("create fresh v2 triggers: {e}"))?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(|e| format!("set fresh user_version: {e}"))?;
    tx.commit()
        .map_err(|e| format!("commit recreate tx: {e}"))
}

fn table_has_column(conn: &Connection, table: &str, col: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else {
        return false;
    };
    rows.flatten().any(|name| name.eq_ignore_ascii_case(col))
}

fn append_metadata_where(
    sql: &mut String,
    params_vec: &mut Vec<Value>,
    root_keys: &[String],
    query: &SearchQuery,
    now_secs: i64,
) {
    sql.push_str(" AND f.root IN (");
    for (idx, rk) in root_keys.iter().enumerate() {
        if idx > 0 {
            sql.push(',');
        }
        sql.push('?');
        params_vec.push(Value::Text(rk.clone()));
    }
    sql.push(')');

    if query.kind != FileKind::All {
        sql.push_str(" AND f.kind = ?");
        params_vec.push(Value::Text(query.kind.as_db_str().to_string()));
    }

    if !query.extensions.is_empty() {
        sql.push_str(" AND f.ext IN (");
        for (idx, ext) in query.extensions.iter().enumerate() {
            if idx > 0 {
                sql.push(',');
            }
            sql.push('?');
            params_vec.push(Value::Text(ext.clone()));
        }
        sql.push(')');
    }

    const MB: i64 = 1024 * 1024;
    match query.size_filter {
        SizeFilter::Any => {}
        SizeFilter::Under1Mb => {
            sql.push_str(" AND f.size < ?");
            params_vec.push(Value::Integer(MB));
        }
        SizeFilter::Mb1To10 => {
            sql.push_str(" AND f.size BETWEEN ? AND ?");
            params_vec.push(Value::Integer(MB));
            params_vec.push(Value::Integer(10 * MB));
        }
        SizeFilter::Over10Mb => {
            sql.push_str(" AND f.size > ?");
            params_vec.push(Value::Integer(10 * MB));
        }
    }

    if let Some(cut) = query.date_filter.cutoff_unix_secs(now_secs) {
        sql.push_str(" AND f.mtime_secs >= ?");
        params_vec.push(Value::Integer(cut));
    }
}

fn bm25_to_score(rank: f64) -> i32 {
    // SQLite bm25() returns negative values where more negative = more relevant.
    let boost = (-rank).clamp(0.0, 35.0);
    (60.0 + boost).round() as i32
}

fn clean_fts_snippet(raw: &str) -> Option<String> {
    let compacted = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if compacted.is_empty() {
        None
    } else {
        Some(compacted)
    }
}

fn has_cased_non_ascii(s: &str) -> bool {
    s.chars()
        .any(|c| !c.is_ascii() && (c.is_uppercase() || c.is_lowercase()))
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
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
    is_cloud_only: bool,
}

struct LocalDiscoveredBatch<'a> {
    local: Vec<DiscoveredFile>,
    shared: &'a Mutex<Vec<DiscoveredFile>>,
}

impl Drop for LocalDiscoveredBatch<'_> {
    fn drop(&mut self) {
        if !self.local.is_empty()
            && let Ok(mut guard) = self.shared.lock()
        {
            guard.append(&mut self.local);
        }
    }
}

// ============================================================================
// Resident DB Worker Pool (Writer + Dedicated Search Reader + Preview Reader)
// ============================================================================

/// Incremental batch streamed from the resident search worker back to the UI.
pub enum SearchBatch {
    Filename(Vec<SearchHit>),
    Final(Vec<SearchHit>),
}

enum WriterCmd {
    SyncFolders {
        roots: Vec<PathBuf>,
        respect_gitignore: bool,
        cancel: Arc<AtomicBool>,
        reply: async_channel::Sender<Result<(IndexStats, usize, usize), String>>,
    },
    RemoveRoot {
        root: PathBuf,
        reply: async_channel::Sender<IndexStats>,
    },
    ClearAll {
        reply: async_channel::Sender<Result<IndexStats, String>>,
    },
    Shutdown,
}

enum SearchCmd {
    HybridSearch {
        roots: Vec<PathBuf>,
        query: Box<SearchQuery>,
        respect_gitignore: bool,
        cancel: Arc<AtomicBool>,
        max_results: usize,
        reply: async_channel::Sender<SearchBatch>,
    },
    Shutdown,
}

enum PreviewCmd {
    GetCachedContent {
        path: PathBuf,
        cancel: Arc<AtomicBool>,
        reply: async_channel::Sender<Option<(String, bool)>>,
    },
    GetStats {
        reply: async_channel::Sender<IndexStats>,
    },
    Shutdown,
}

struct DbInitLatch {
    state: Mutex<Option<Result<(), String>>>,
    cvar: Condvar,
}

impl DbInitLatch {
    fn new() -> Self {
        Self {
            state: Mutex::new(None),
            cvar: Condvar::new(),
        }
    }

    fn signal(&self, res: Result<(), String>) {
        if let Ok(mut guard) = self.state.lock() {
            *guard = Some(res);
            self.cvar.notify_all();
        }
    }

    fn wait(&self) -> Result<(), String> {
        let Ok(mut guard) = self.state.lock() else {
            return Err("db init latch poisoned".into());
        };
        while guard.is_none() {
            guard = match self.cvar.wait(guard) {
                Ok(g) => g,
                Err(_) => return Err("db init latch poisoned".into()),
            };
        }
        guard.clone().unwrap_or_else(|| Err("db init failed".into()))
    }
}

/// Handle to resident SQLite worker threads that keep read-write and read-only (`query_only = ON`)
/// connections hot across searches, previews, and incremental indexing without re-opening SQLite.
#[derive(Clone)]
pub struct DbService {
    writer_tx: async_channel::Sender<WriterCmd>,
    search_tx: async_channel::Sender<SearchCmd>,
    preview_tx: async_channel::Sender<PreviewCmd>,
}

impl DbService {
    /// Spawns the resident writer, search-reader, and preview-reader threads asynchronously.
    /// Does not block the caller (UI thread) on SQLite I/O or schema migration.
    pub fn spawn(db_path: PathBuf) -> Self {
        let init_latch = Arc::new(DbInitLatch::new());

        let (writer_tx, writer_rx) = async_channel::unbounded::<WriterCmd>();
        let (search_tx, search_rx) = async_channel::unbounded::<SearchCmd>();
        let (preview_tx, preview_rx) = async_channel::unbounded::<PreviewCmd>();

        // 1. Resident Writer Thread (initializes/migrates schema v2 off the UI thread)
        {
            let path = db_path.clone();
            let latch = Arc::clone(&init_latch);
            let _ = std::thread::Builder::new()
                .name("db-writer".into())
                .spawn(move || {
                    let mut db = match IndexDb::open(&path) {
                        Ok(d) => {
                            latch.signal(Ok(()));
                            Some(d)
                        }
                        Err(e) => {
                            latch.signal(Err(e));
                            None
                        }
                    };

                    while let Ok(cmd) = writer_rx.recv_blocking() {
                        match cmd {
                            WriterCmd::SyncFolders {
                                roots,
                                respect_gitignore,
                                cancel,
                                reply,
                            } => {
                                if db.is_none() {
                                    db = IndexDb::open(&path).ok();
                                }
                                let res = match db.as_mut() {
                                    Some(conn) => {
                                        let mut total_scanned = 0usize;
                                        let mut total_extracted = 0usize;
                                        for root in &roots {
                                            if cancel.load(Ordering::Relaxed) {
                                                break;
                                            }
                                            if let Ok(summary) =
                                                conn.sync_folder(root, respect_gitignore, &cancel)
                                            {
                                                total_scanned += summary.scanned;
                                                total_extracted += summary.extracted;
                                            }
                                        }
                                        Ok((conn.stats(), total_scanned, total_extracted))
                                    }
                                    None => Err(format!("failed to open index db: {}", path.display())),
                                };
                                let _ = reply.send_blocking(res);
                            }
                            WriterCmd::RemoveRoot { root, reply } => {
                                if db.is_none() {
                                    db = IndexDb::open(&path).ok();
                                }
                                let stats = db
                                    .as_mut()
                                    .map(|conn| {
                                        let _ = conn.remove_root(&root);
                                        conn.stats()
                                    })
                                    .unwrap_or_default();
                                let _ = reply.send_blocking(stats);
                            }
                            WriterCmd::ClearAll { reply } => {
                                if db.is_none() {
                                    db = IndexDb::open(&path).ok();
                                }
                                let res = match db.as_mut() {
                                    Some(conn) => conn.clear_all().map(|()| conn.stats()),
                                    None => Err(format!("failed to open index db: {}", path.display())),
                                };
                                let _ = reply.send_blocking(res);
                            }
                            WriterCmd::Shutdown => break,
                        }
                    }
                });
        }

        // 2. Resident Search Reader Thread (`PRAGMA query_only = ON`, hot page cache)
        {
            let path = db_path.clone();
            let latch = Arc::clone(&init_latch);
            let _ = std::thread::Builder::new()
                .name("db-search-reader".into())
                .spawn(move || {
                    let mut db_opt: Option<IndexDb> = None;
                    while let Ok(cmd) = search_rx.recv_blocking() {
                        match cmd {
                            SearchCmd::HybridSearch {
                                roots,
                                query,
                                respect_gitignore,
                                cancel,
                                max_results,
                                reply,
                            } => {
                                if cancel.load(Ordering::Relaxed) {
                                    continue;
                                }

                                let filename_hits = if query.scope != SearchScope::Content {
                                    scan_filenames_parallel(
                                        &roots,
                                        &query,
                                        respect_gitignore,
                                        &cancel,
                                        max_results,
                                    )
                                } else {
                                    Vec::new()
                                };

                                if cancel.load(Ordering::Relaxed) {
                                    continue;
                                }

                                let needs_content = query.scope != SearchScope::Filename
                                    && query.has_text_criteria();
                                if !needs_content {
                                    let _ = reply.send_blocking(SearchBatch::Final(filename_hits));
                                    continue;
                                }

                                if !filename_hits.is_empty() {
                                    let _ = reply
                                        .send_blocking(SearchBatch::Filename(filename_hits.clone()));
                                }

                                if db_opt.is_none() && latch.wait().is_ok() {
                                    db_opt = IndexDb::open_readonly(&path).ok();
                                }

                                if cancel.load(Ordering::Relaxed) {
                                    continue;
                                }

                                let content_hits = db_opt
                                    .as_ref()
                                    .and_then(|db| {
                                        db.search_content(&roots, &query, &cancel, max_results).ok()
                                    })
                                    .unwrap_or_default();

                                if cancel.load(Ordering::Relaxed) {
                                    continue;
                                }

                                let merged =
                                    merge_hybrid_hits(filename_hits, content_hits, max_results);
                                let _ = reply.send_blocking(SearchBatch::Final(merged));
                            }
                            SearchCmd::Shutdown => break,
                        }
                    }
                });
        }

        // 3. Resident Preview & Stats Reader Thread (`PRAGMA query_only = ON`, never blocked by search/writes)
        {
            let path = db_path;
            let latch = Arc::clone(&init_latch);
            let _ = std::thread::Builder::new()
                .name("db-preview-reader".into())
                .spawn(move || {
                    let mut db_opt: Option<IndexDb> = None;
                    while let Ok(cmd) = preview_rx.recv_blocking() {
                        match cmd {
                            PreviewCmd::GetCachedContent {
                                path: target_path,
                                cancel,
                                reply,
                            } => {
                                if cancel.load(Ordering::Relaxed) {
                                    let _ = reply.send_blocking(None);
                                    continue;
                                }
                                if db_opt.is_none() && latch.wait().is_ok() {
                                    db_opt = IndexDb::open_readonly(&path).ok();
                                }
                                if cancel.load(Ordering::Relaxed) {
                                    let _ = reply.send_blocking(None);
                                    continue;
                                }
                                let cached = db_opt
                                    .as_ref()
                                    .and_then(|db| db.get_cached_content(&target_path));
                                let _ = reply.send_blocking(cached);
                            }
                            PreviewCmd::GetStats { reply } => {
                                if db_opt.is_none() && latch.wait().is_ok() {
                                    db_opt = IndexDb::open_readonly(&path).ok();
                                }
                                let stats = db_opt
                                    .as_ref()
                                    .map(IndexDb::stats)
                                    .unwrap_or_default();
                                let _ = reply.send_blocking(stats);
                            }
                            PreviewCmd::Shutdown => break,
                        }
                    }
                });
        }

        Self {
            writer_tx,
            search_tx,
            preview_tx,
        }
    }

    pub fn fetch_stats(&self) -> async_channel::Receiver<IndexStats> {
        let (tx, rx) = async_channel::bounded(1);
        let _ = self.preview_tx.send_blocking(PreviewCmd::GetStats { reply: tx });
        rx
    }

    pub fn get_cached_content_blocking(
        &self,
        path: PathBuf,
        cancel: Arc<AtomicBool>,
    ) -> Option<(String, bool)> {
        let (tx, rx) = async_channel::bounded(1);
        if self
            .preview_tx
            .send_blocking(PreviewCmd::GetCachedContent {
                path,
                cancel,
                reply: tx,
            })
            .is_err()
        {
            return None;
        }
        rx.recv_blocking().ok().flatten()
    }

    pub fn start_hybrid_search(
        &self,
        roots: Vec<PathBuf>,
        query: SearchQuery,
        respect_gitignore: bool,
        cancel: Arc<AtomicBool>,
        max_results: usize,
    ) -> async_channel::Receiver<SearchBatch> {
        let (tx, rx) = async_channel::unbounded();
        let _ = self.search_tx.send_blocking(SearchCmd::HybridSearch {
            roots,
            query: Box::new(query),
            respect_gitignore,
            cancel,
            max_results,
            reply: tx,
        });
        rx
    }

    pub fn start_sync_folders(
        &self,
        roots: Vec<PathBuf>,
        respect_gitignore: bool,
        cancel: Arc<AtomicBool>,
    ) -> async_channel::Receiver<Result<(IndexStats, usize, usize), String>> {
        let (tx, rx) = async_channel::bounded(1);
        let _ = self.writer_tx.send_blocking(WriterCmd::SyncFolders {
            roots,
            respect_gitignore,
            cancel,
            reply: tx,
        });
        rx
    }

    pub fn remove_root(&self, root: PathBuf) -> async_channel::Receiver<IndexStats> {
        let (tx, rx) = async_channel::bounded(1);
        let _ = self
            .writer_tx
            .send_blocking(WriterCmd::RemoveRoot { root, reply: tx });
        rx
    }

    pub fn clear_all(&self) -> async_channel::Receiver<Result<IndexStats, String>> {
        let (tx, rx) = async_channel::bounded(1);
        let _ = self
            .writer_tx
            .send_blocking(WriterCmd::ClearAll { reply: tx });
        rx
    }

    pub fn shutdown(&self) {
        let _ = self.writer_tx.send_blocking(WriterCmd::Shutdown);
        let _ = self.search_tx.send_blocking(SearchCmd::Shutdown);
        let _ = self.preview_tx.send_blocking(PreviewCmd::Shutdown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::search::parse_query;
    use crate::core::types::{
        DateFilter, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        FILE_ATTRIBUTE_RECALL_ON_OPEN, SearchScope, SizeFilter, is_cloud_only_attributes,
    };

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
        assert_eq!(db.stats().indexed_docs, 2);

        // Second sync without changes skips all files (mtime + size unchanged)
        let s2 = db.sync_folder(work.path(), true, &cancel).unwrap();
        assert_eq!(s2.scanned, 2);
        assert_eq!(s2.extracted, 0);
        assert_eq!(s2.skipped, 2);

        // Read-only connection (`PRAGMA query_only = ON`) can run FTS5 + bm25 + snippet
        let ro_db = IndexDb::open_readonly(&db_path).unwrap();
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
        let hits = ro_db
            .search_content(&[work.path().to_path_buf()], &q_trigram, &cancel, 50)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "spec_jp.md");
        assert!(hits[0].snippet.as_deref().unwrap_or("").contains("ノイズ対策"));
        assert!(!hits[0].size_display.is_empty());
        assert!(!hits[0].mtime_display.is_empty());

        // Short 2-char Japanese query ("電源") via SQL LIKE fallback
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
        let hits_short = ro_db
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
        let hits_excl = ro_db
            .search_content(&[work.path().to_path_buf()], &q_excl, &cancel, 50)
            .unwrap();
        assert!(hits_excl.is_empty());

        // Update file content -> trigger updates external-content FTS5 via rowid cleanly
        std::fs::write(
            work.path().join("spec_jp.md"),
            "電源回路の改訂版ガイド\n高速アルゴリズムと放熱設計の解説。",
        )
        .unwrap();
        let s_upd = db.sync_folder(work.path(), true, &cancel).unwrap();
        assert_eq!(s_upd.extracted, 1);

        let hits_old = ro_db
            .search_content(&[work.path().to_path_buf()], &q_trigram, &cancel, 50)
            .unwrap();
        assert!(hits_old.is_empty(), "old term should be removed from FTS5");

        let q_new = parse_query(
            "放熱設計",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_new = ro_db
            .search_content(&[work.path().to_path_buf()], &q_new, &cancel, 50)
            .unwrap();
        assert_eq!(hits_new.len(), 1);
        assert_eq!(hits_new[0].filename, "spec_jp.md");

        // Delete a file and resync -> pruned cleanly from files, doc_content, and doc_fts
        std::fs::remove_file(work.path().join("engine.rs")).unwrap();
        let s3 = db.sync_folder(work.path(), true, &cancel).unwrap();
        assert_eq!(s3.removed, 1);
        assert_eq!(db.stats().total_files, 1);
        assert_eq!(db.stats().indexed_docs, 1);

        let q_deleted = parse_query(
            "blazing",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_deleted = ro_db
            .search_content(&[work.path().to_path_buf()], &q_deleted, &cancel, 50)
            .unwrap();
        assert!(hits_deleted.is_empty());

        // Clear all resets everything cleanly
        db.clear_all().unwrap();
        assert_eq!(db.stats().total_files, 0);
        assert_eq!(db.stats().indexed_docs, 0);
    }

    #[test]
    fn migrates_legacy_v1_schema_to_v2_external_content_fts5() {
        let work = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("legacy_v1.db");

        let root_key = normalize_path_key(work.path());
        let file_path = work.path().join("manual.md");
        let file_key = normalize_path_key(&file_path);

        // Manually create a v1 database (user_version = 0, standalone doc_fts, no has_content)
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE files (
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
                 CREATE TABLE doc_content (
                     path TEXT PRIMARY KEY,
                     content TEXT NOT NULL
                 );
                 CREATE VIRTUAL TABLE doc_fts USING fts5(
                     path UNINDEXED,
                     filename,
                     content,
                     tokenize='trigram'
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO files (root, path, display_path, rel_path, filename, ext, kind, size, mtime_secs, is_scanned_pdf, indexed_at)
                 VALUES (?1, ?2, ?3, 'manual.md', 'manual.md', 'md', 'text', 120, 1700000000, 0, 1700000000)",
                params![root_key, file_key, file_path.to_string_lossy().to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO doc_content (path, content) VALUES (?1, ?2)",
                params![file_key, "マイグレーション検証ドキュメント: 外部コンテンツFTS5テスト"],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO doc_fts (path, filename, content) VALUES (?1, 'manual.md', ?2)",
                params![file_key, "マイグレーション検証ドキュメント: 外部コンテンツFTS5テスト"],
            )
            .unwrap();
        }

        // Opening via IndexDb::open automatically migrates to v2 without losing indexed data
        let db = IndexDb::open(&db_path).unwrap();
        let ver: i64 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        assert_eq!(db.stats().total_files, 1);
        assert_eq!(db.stats().indexed_docs, 1);

        let q = parse_query(
            "外部コンテンツ",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let hits = db
            .search_content(&[work.path().to_path_buf()], &q, &cancel, 20)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "manual.md");
        assert!(hits[0].snippet.as_deref().unwrap_or("").contains("外部コンテンツ"));
    }

    #[test]
    fn sql_where_filtering_does_not_drop_hits_across_roots_or_kinds() {
        let root_a = tempfile::tempdir().unwrap();
        let root_b = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("filter_test.db");

        // Create 15 matching files in root_a and 1 matching .rs file in root_b
        for i in 0..15 {
            std::fs::write(
                root_a.path().join(format!("note_{i:02}.txt")),
                "共通キーワードのテキストデータです",
            )
            .unwrap();
        }
        std::fs::write(
            root_b.path().join("target.rs"),
            "fn target() { /* 共通キーワードのコード */ }",
        )
        .unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let mut db = IndexDb::open(&db_path).unwrap();
        db.sync_folder(root_a.path(), true, &cancel).unwrap();
        db.sync_folder(root_b.path(), true, &cancel).unwrap();

        // Even with max_results = 2, filtering to root_b + FileKind::Code must find target.rs!
        let q = parse_query(
            "共通キーワード",
            false,
            SearchScope::Content,
            FileKind::Code,
            DateFilter::Any,
            SizeFilter::Any,
            "rs",
        )
        .unwrap();
        let hits = db
            .search_content(&[root_b.path().to_path_buf()], &q, &cancel, 2)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "target.rs");
    }

    #[test]
    fn cloud_only_windows_attribute_flags_detected() {
        assert!(!is_cloud_only_attributes(0x0000_0020)); // FILE_ATTRIBUTE_ARCHIVE
        assert!(is_cloud_only_attributes(FILE_ATTRIBUTE_OFFLINE));
        assert!(is_cloud_only_attributes(FILE_ATTRIBUTE_RECALL_ON_OPEN));
        assert!(is_cloud_only_attributes(
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        ));
        assert!(is_cloud_only_attributes(
            0x0000_0020 | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        ));
    }

    #[test]
    fn resident_db_service_serves_sync_search_and_preview() {
        let work = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("resident.db");

        std::fs::write(
            work.path().join("guide.txt"),
            "常駐ワーカーテストの本文データです。",
        )
        .unwrap();

        let service = DbService::spawn(db_path);
        let cancel = Arc::new(AtomicBool::new(false));
        let (stats, scanned, extracted) = service
            .start_sync_folders(vec![work.path().to_path_buf()], true, Arc::clone(&cancel))
            .recv_blocking()
            .unwrap()
            .unwrap();
        assert_eq!(scanned, 1);
        assert_eq!(extracted, 1);
        assert_eq!(stats.indexed_docs, 1);

        let q = parse_query(
            "常駐ワーカー",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let rx = service.start_hybrid_search(
            vec![work.path().to_path_buf()],
            q,
            true,
            Arc::clone(&cancel),
            20,
        );
        let mut final_hits = Vec::new();
        while let Ok(batch) = rx.recv_blocking() {
            if let SearchBatch::Final(hits) = batch {
                final_hits = hits;
            }
        }
        assert_eq!(final_hits.len(), 1);
        assert_eq!(final_hits[0].filename, "guide.txt");

        let cached = service
            .get_cached_content_blocking(work.path().join("guide.txt"), cancel)
            .unwrap();
        assert!(cached.0.contains("常駐ワーカーテスト"));
        service.shutdown();
    }

    #[test]
    fn chunked_sync_handles_over_batch_size_and_corrupt_schema_recovery() {
        let work = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("chunked.db");

        // Create 230 files (> SYNC_BATCH_SIZE = 200) to exercise multi-batch commits
        for i in 0..230 {
            let body = if i == 225 {
                "最終バッチの特殊トークン: BATCH_TAIL_MARKER"
            } else {
                "通常ドキュメント本文テキスト"
            };
            std::fs::write(work.path().join(format!("doc_{i:03}.txt")), body).unwrap();
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let mut db = IndexDb::open(&db_path).unwrap();
        let summary = db.sync_folder(work.path(), true, &cancel).unwrap();
        assert_eq!(summary.scanned, 230);
        assert_eq!(summary.extracted, 230);
        assert_eq!(db.stats().total_files, 230);
        assert_eq!(db.stats().indexed_docs, 230);

        let q = parse_query(
            "BATCH_TAIL_MARKER",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits = db
            .search_content(&[work.path().to_path_buf()], &q, &cancel, 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "doc_225.txt");

        // Verify corrupt/incompatible legacy schema recovers cleanly instead of failing
        let broken_path = db_dir.path().join("broken.db");
        {
            let conn = Connection::open(&broken_path).unwrap();
            conn.execute_batch("CREATE TABLE doc_content (weird_col INT);")
                .unwrap();
        }
        let recovered = IndexDb::open(&broken_path).unwrap();
        assert_eq!(recovered.stats().total_files, 0);
    }
}
