use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ignore::WalkBuilder;
use rayon::prelude::*;
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params, params_from_iter};

use crate::core::bigram_index::{BigramDocMeta, BigramIndex};
use crate::core::extract::extract_document_cancellable;
use crate::core::file_index::{FileIndex, FileIndexRecord, derive_root_display};
use crate::core::search::{SearchQuery, build_snippet, matches_text_query, merge_hybrid_hits};
use crate::core::types::{
    FileKind, HitSource, IndexProgress, IndexStats, SearchHit, SearchScope, SyncSummary,
    is_cloud_only_metadata, normalize_path_key, relative_display,
};
use crate::core::watcher::{
    DEFAULT_WATCH_DEBOUNCE_MS, EXCLUDED_DIR_NAMES, FolderWatcher, WatchBatch,
    is_path_ignored_in_root,
};

/// Current SQLite schema version:
/// - v1 (user_version = 0): standalone `doc_fts` + `doc_content(path, content)`
/// - v2 (user_version = 2): external-content `doc_fts(content='doc_content', content_rowid='id')`
///   with O(1) rowid triggers, `files.has_content`, and optimized indexes.
pub const SCHEMA_VERSION: i64 = 2;

/// Number of files extracted & committed per transaction batch during `sync_folder`.
const SYNC_BATCH_SIZE: usize = 200;
/// Number of documents streamed per parallel batch while building `BigramIndex` on startup.
const BIGRAM_LOAD_BATCH_SIZE: usize = 512;
/// Candidate threshold above which pure >=3-char queries delegate to FTS5 `bm25()`/`snippet()`.
const BIGRAM_DIRECT_PK_THRESHOLD: usize = 120;
/// Primary-key batch size for Stage-2 SQLite `doc_content` lookups.
const STAGE2_PK_BATCH_SIZE: usize = 64;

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

    /// Loads all file metadata from SQLite `files` into a compact in-memory SoA `FileIndex`.
    pub fn load_file_index(&self) -> Result<FileIndex, String> {
        let count: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize;
        let mut idx = FileIndex::with_capacity(count);
        let mut root_displays: HashMap<String, String> = HashMap::new();

        let mut stmt = self
            .conn
            .prepare(
                "SELECT root, path, display_path, rel_path, ext, kind, size, mtime_secs, is_scanned_pdf, has_content
                 FROM files",
            )
            .map_err(|e| format!("prepare load_file_index: {e}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("query load_file_index: {e}"))?;

        while let Some(row) = rows
            .next()
            .map_err(|e| format!("step load_file_index: {e}"))?
        {
            let root_key: String = row.get(0).unwrap_or_default();
            let path_key: String = row.get(1).unwrap_or_default();
            let display_path: String = row.get(2).unwrap_or_default();
            let rel_path: String = row.get(3).unwrap_or_default();
            let ext: String = row.get(4).unwrap_or_default();
            let kind_str: String = row.get(5).unwrap_or_default();
            let size = row.get::<_, i64>(6).unwrap_or(0).max(0) as u64;
            let mtime_secs: i64 = row.get(7).unwrap_or(0);
            let is_scanned_pdf = row.get::<_, i64>(8).unwrap_or(0) != 0;
            let has_content = row.get::<_, i64>(9).unwrap_or(0) != 0;

            let root_display = root_displays
                .entry(root_key.clone())
                .or_insert_with(|| derive_root_display(&root_key, &display_path, &rel_path))
                .clone();

            idx.upsert(&FileIndexRecord {
                root_key,
                root_display,
                path_key,
                rel_path,
                ext,
                kind: FileKind::from_db_str(&kind_str),
                size,
                mtime_secs,
                is_scanned_pdf,
                has_content,
            });
        }
        Ok(idx)
    }

    /// Streams `doc_content JOIN files` in batches to construct the in-memory `BigramIndex`
    /// without retaining document bodies in RAM. Checks `cancel` between batches.
    pub fn load_bigram_index(&self, cancel: &AtomicBool) -> Result<BigramIndex, String> {
        let mut bi = BigramIndex::new();
        let mut stmt = self
            .conn
            .prepare(
                "SELECT c.id, f.path, f.root, f.ext, f.kind, f.size, f.mtime_secs, c.content
                 FROM doc_content c
                 JOIN files f ON f.path = c.path",
            )
            .map_err(|e| format!("prepare load_bigram_index: {e}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("query load_bigram_index: {e}"))?;

        let mut batch: Vec<(u32, BigramDocMeta, String)> =
            Vec::with_capacity(BIGRAM_LOAD_BATCH_SIZE);

        while let Some(row) = rows
            .next()
            .map_err(|e| format!("step load_bigram_index: {e}"))?
        {
            if cancel.load(Ordering::Relaxed) {
                return Ok(bi);
            }
            let doc_id_i64: i64 = row.get(0).unwrap_or(0);
            if doc_id_i64 <= 0 || doc_id_i64 > u32::MAX as i64 {
                continue;
            }
            let content: String = row.get(7).unwrap_or_default();
            if content.is_empty() {
                continue;
            }
            let meta = BigramDocMeta {
                path_key: row.get(1).unwrap_or_default(),
                root_key: row.get(2).unwrap_or_default(),
                ext: row.get(3).unwrap_or_default(),
                kind: FileKind::from_db_str(&row.get::<_, String>(4).unwrap_or_default()),
                size: row.get::<_, i64>(5).unwrap_or(0).max(0) as u64,
                mtime_secs: row.get(6).unwrap_or(0),
            };
            batch.push((doc_id_i64 as u32, meta, content));

            if batch.len() >= BIGRAM_LOAD_BATCH_SIZE {
                bi.insert_batch_parallel(std::mem::take(&mut batch));
            }
        }
        if !batch.is_empty() && !cancel.load(Ordering::Relaxed) {
            bi.insert_batch_parallel(batch);
        }
        if !cancel.load(Ordering::Relaxed) {
            bi.optimize_memory();
        }
        Ok(bi)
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

    /// Incrementally synchronizes `root` against SQLite only.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn sync_folder(
        &mut self,
        root: &Path,
        respect_gitignore: bool,
        cancel: &Arc<AtomicBool>,
    ) -> Result<SyncSummary, String> {
        self.sync_folder_with_indexes(root, respect_gitignore, cancel, None, None, None)
    }

    /// Incrementally synchronizes `root` against SQLite AND immediately reflects each committed
    /// batch into the shared in-memory `FileIndex` (B1) and `BigramIndex` (B3) so files become
    /// searchable progressively while syncing.
    pub fn sync_folder_with_indexes(
        &mut self,
        root: &Path,
        respect_gitignore: bool,
        cancel: &Arc<AtomicBool>,
        file_index: Option<&Arc<RwLock<Arc<FileIndex>>>>,
        bigram_index: Option<&Arc<RwLock<Option<Arc<BigramIndex>>>>>,
        on_batch_progress: Option<&dyn Fn(IndexProgress, bool)>,
    ) -> Result<SyncSummary, String> {
        if !root.is_dir() {
            return Err(format!("folder not found: {}", root.display()));
        }

        let root_key = normalize_path_key(root);
        let root_display = root.to_string_lossy().to_string();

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

        let files = discover_files_in_root(root, root, respect_gitignore, cancel);
        if cancel.load(Ordering::Relaxed) {
            return Ok(SyncSummary {
                scanned: 0,
                extracted: 0,
                skipped: 0,
                removed: 0,
            });
        }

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

            if let Some(fi) = file_index {
                update_file_index(fi, |idx| {
                    for key in del_chunk {
                        idx.remove_by_path_key(key);
                    }
                });
            }
            if let Some(bi) = bigram_index {
                update_bigram_index(bi, |idx| {
                    for key in del_chunk {
                        idx.remove_by_path_key(key);
                    }
                });
            }
        }

        // Chunked parallel extraction + chunked commits (200 files per batch):
        // keeps memory bounded, allows concurrent WAL reads mid-sync, preserves progress on cancel,
        // and immediately publishes every committed batch into FileIndex + BigramIndex!
        let mut processed_so_far = skipped;
        if let Some(cb) = on_batch_progress {
            let first_name = to_update
                .first()
                .map(|f| f.filename.clone())
                .unwrap_or_default();
            cb(
                IndexProgress {
                    processed: processed_so_far,
                    total: scanned,
                    current_file: first_name,
                    stats: self.stats(),
                },
                false,
            );
        }

        let extracted_total = AtomicUsize::new(0);
        for chunk in to_update.chunks(SYNC_BATCH_SIZE) {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let last_name = chunk
                .last()
                .map(|f| f.filename.clone())
                .unwrap_or_default();
            let extracted_batch: Vec<(&DiscoveredFile, String, bool)> = chunk
                .par_iter()
                .filter_map(|f| {
                    if cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    if f.is_cloud_only || !f.kind.is_content_indexable() {
                        Some((f, String::new(), false))
                    } else {
                        match extract_document_cancellable(&f.path, cancel) {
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

            let committed = self.commit_extracted_batch(
                &root_key,
                &root_display,
                &extracted_batch,
                file_index,
                bigram_index,
            )?;

            processed_so_far = (processed_so_far + committed).min(scanned);
            if committed > 0
                && let Some(cb) = on_batch_progress
            {
                cb(
                    IndexProgress {
                        processed: processed_so_far,
                        total: scanned,
                        current_file: last_name,
                        stats: self.stats(),
                    },
                    true,
                );
            }
        }

        Ok(SyncSummary {
            scanned,
            extracted: extracted_total.load(Ordering::Relaxed),
            skipped,
            removed,
        })
    }

    /// Commits a batch of extracted files to SQLite (with fresh AUTOINCREMENT `doc_id`s on
    /// `doc_content`) and mirrors the changes into `FileIndex` + `BigramIndex`.
    fn commit_extracted_batch(
        &mut self,
        root_key: &str,
        root_display: &str,
        extracted_batch: &[(&DiscoveredFile, String, bool)],
        file_index: Option<&Arc<RwLock<Arc<FileIndex>>>>,
        bigram_index: Option<&Arc<RwLock<Option<Arc<BigramIndex>>>>>,
    ) -> Result<usize, String> {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);

        let mut file_records: Vec<FileIndexRecord> = Vec::with_capacity(extracted_batch.len());
        let mut bigram_upserts: Vec<(u32, BigramDocMeta, String)> = Vec::new();
        let mut bigram_removals: Vec<String> = Vec::new();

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
            let mut del_content = tx
                .prepare("DELETE FROM doc_content WHERE path = ?1")
                .map_err(|e| format!("prep del_content: {e}"))?;
            let mut ins_content = tx
                .prepare("INSERT INTO doc_content (path, filename, content) VALUES (?1, ?2, ?3)")
                .map_err(|e| format!("prep ins_content: {e}"))?;

            for (f, content, is_scanned_pdf) in extracted_batch {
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

                // Always delete previous doc_content row so the new row gets a fresh AUTOINCREMENT id
                // (enables O(1) tombstone retirement in BigramIndex and O(1) FTS5 trigger sync).
                let _ = del_content.execute([&f.key]);
                if has_content {
                    if ins_content
                        .execute(params![f.key, f.filename, content])
                        .is_ok()
                    {
                        let new_id = tx.last_insert_rowid();
                        if new_id > 0 && new_id <= u32::MAX as i64 && bigram_index.is_some() {
                            bigram_upserts.push((
                                new_id as u32,
                                BigramDocMeta {
                                    path_key: f.key.clone(),
                                    root_key: root_key.to_string(),
                                    ext: f.ext.clone(),
                                    kind: f.kind,
                                    size: f.size,
                                    mtime_secs: f.mtime_secs,
                                },
                                content.clone(),
                            ));
                        }
                    }
                } else if bigram_index.is_some() {
                    bigram_removals.push(f.key.clone());
                }

                if file_index.is_some() {
                    file_records.push(FileIndexRecord {
                        root_key: root_key.to_string(),
                        root_display: root_display.to_string(),
                        path_key: f.key.clone(),
                        rel_path: f.rel_path.clone(),
                        ext: f.ext.clone(),
                        kind: f.kind,
                        size: f.size,
                        mtime_secs: f.mtime_secs,
                        is_scanned_pdf: *is_scanned_pdf,
                        has_content,
                    });
                }
            }
        }
        tx.commit()
            .map_err(|e| format!("commit sync batch tx: {e}"))?;

        // Publish into in-memory indexes immediately after SQLite commit succeeds
        if let Some(fi) = file_index
            && !file_records.is_empty()
        {
            update_file_index(fi, |idx| {
                for rec in &file_records {
                    idx.upsert(rec);
                }
            });
        }
        if let Some(bi) = bigram_index
            && (!bigram_upserts.is_empty() || !bigram_removals.is_empty())
        {
            // Extract tokens outside the write lock so search readers are never stalled
            let extracted_tokens: Vec<_> = bigram_upserts
                .into_par_iter()
                .map(|(doc_id, meta, content)| BigramIndex::extract_tokens(doc_id, meta, &content))
                .collect();
            update_bigram_index(bi, |idx| {
                for key in &bigram_removals {
                    idx.remove_by_path_key(key);
                }
                for tok in extracted_tokens {
                    idx.insert_extracted(tok);
                }
            });
        }

        Ok(extracted_batch.len())
    }

    /// Applies a debounced realtime `WatchBatch` (Create / Modify / Rename / Remove) to
    /// SQLite, `FileIndex` (B1), and `BigramIndex` (B3) incrementally.
    /// Returns `(upserted_count, removed_count)`.
    pub fn apply_watcher_batch(
        &mut self,
        batch: &WatchBatch,
        file_index: Option<&Arc<RwLock<Arc<FileIndex>>>>,
        bigram_index: Option<&Arc<RwLock<Option<Arc<BigramIndex>>>>>,
    ) -> Result<(usize, usize), String> {
        if batch.items.is_empty() {
            return Ok((0, 0));
        }

        let cancel_none = Arc::new(AtomicBool::new(false));
        let mut to_remove_paths: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut discovered_by_root: HashMap<String, (PathBuf, Vec<DiscoveredFile>)> =
            HashMap::new();

        for item in &batch.items {
            if is_path_ignored_in_root(&item.root, &item.path, batch.respect_gitignore) {
                to_remove_paths.push((item.root.clone(), item.path.clone()));
                continue;
            }

            match std::fs::metadata(&item.path) {
                Err(_) => {
                    // Deleted file or deleted/renamed directory
                    to_remove_paths.push((item.root.clone(), item.path.clone()));
                }
                Ok(meta) if meta.is_dir() => {
                    // Created/moved directory: walk its subtree and collect files
                    let root_key = normalize_path_key(&item.root);
                    let files = discover_files_in_root(
                        &item.root,
                        &item.path,
                        batch.respect_gitignore,
                        &cancel_none,
                    );
                    let entry = discovered_by_root
                        .entry(root_key)
                        .or_insert_with(|| (item.root.clone(), Vec::new()));
                    entry.1.extend(files);
                }
                Ok(meta) if meta.is_file() => {
                    if let Some(df) = discovered_from_meta(&item.root, &item.path, &meta) {
                        let root_key = normalize_path_key(&item.root);
                        let entry = discovered_by_root
                            .entry(root_key)
                            .or_insert_with(|| (item.root.clone(), Vec::new()));
                        entry.1.push(df);
                    }
                }
                Ok(_) => {}
            }
        }

        let mut removed_count = 0usize;
        if !to_remove_paths.is_empty() {
            let mut removed_exact_keys: Vec<String> = Vec::new();
            let mut removed_dir_prefixes: Vec<(String, String, String)> = Vec::new();

            let tx = self
                .conn
                .transaction()
                .map_err(|e| format!("begin watch delete tx: {e}"))?;
            {
                let mut del_content_exact = tx
                    .prepare("DELETE FROM doc_content WHERE path = ?1")
                    .map_err(|e| format!("prep watch del content: {e}"))?;
                let mut del_file_exact = tx
                    .prepare("DELETE FROM files WHERE path = ?1")
                    .map_err(|e| format!("prep watch del file: {e}"))?;
                let mut del_content_prefix = tx
                    .prepare("DELETE FROM doc_content WHERE path LIKE ?1 ESCAPE '\\'")
                    .map_err(|e| format!("prep watch del content prefix: {e}"))?;
                let mut del_file_prefix = tx
                    .prepare("DELETE FROM files WHERE path LIKE ?1 ESCAPE '\\'")
                    .map_err(|e| format!("prep watch del file prefix: {e}"))?;

                for (root, path) in &to_remove_paths {
                    let key = normalize_path_key(path);
                    let _ = del_content_exact.execute([&key]);
                    let n_exact = del_file_exact.execute([&key]).unwrap_or(0);
                    if n_exact > 0 {
                        removed_count += n_exact;
                        removed_exact_keys.push(key.clone());
                    }

                    // Also remove nested files if `path` was a deleted/renamed directory
                    let dir_prefix_like = format!("{}\\%", escape_like(key.trim_end_matches('\\')));
                    let _ = del_content_prefix.execute([&dir_prefix_like]);
                    let n_dir = del_file_prefix.execute([&dir_prefix_like]).unwrap_or(0);
                    if n_dir > 0 {
                        removed_count += n_dir;
                        let root_key = normalize_path_key(root);
                        let rel_lc = relative_display(root, path).to_lowercase();
                        removed_dir_prefixes.push((root_key, rel_lc, key));
                    }
                }
            }
            tx.commit()
                .map_err(|e| format!("commit watch delete tx: {e}"))?;

            if let Some(fi) = file_index {
                update_file_index(fi, |idx| {
                    for k in &removed_exact_keys {
                        idx.remove_by_path_key(k);
                    }
                    for (rk, rel_lc, _) in &removed_dir_prefixes {
                        idx.remove_dir_prefix(rk, rel_lc);
                    }
                });
            }
            if let Some(bi) = bigram_index {
                update_bigram_index(bi, |idx| {
                    for k in &removed_exact_keys {
                        idx.remove_by_path_key(k);
                    }
                    for (_, _, dir_key) in &removed_dir_prefixes {
                        idx.remove_dir_prefix(dir_key);
                    }
                });
            }
        }

        let mut upserted_count = 0usize;
        for (root_key, (root_path, mut files)) in discovered_by_root {
            // Deduplicate by normalized path key within the batch
            let mut dedup: HashSet<String> = HashSet::with_capacity(files.len());
            files.retain(|f| dedup.insert(f.key.clone()));

            // Filter out unchanged files (same mtime + size in SQLite) to skip redundant extraction
            let mut changed_files: Vec<DiscoveredFile> = Vec::with_capacity(files.len());
            {
                let mut check_stmt = self
                    .conn
                    .prepare("SELECT mtime_secs, size FROM files WHERE path = ?1")
                    .map_err(|e| format!("prep watch check: {e}"))?;
                for f in files {
                    let unchanged = check_stmt
                        .query_row([&f.key], |r| {
                            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as u64))
                        })
                        .optional()
                        .ok()
                        .flatten()
                        .is_some_and(|(m, s)| m == f.mtime_secs && s == f.size);
                    if !unchanged {
                        changed_files.push(f);
                    }
                }
            }

            if changed_files.is_empty() {
                continue;
            }

            let root_display = root_path.to_string_lossy().to_string();
            for chunk in changed_files.chunks(SYNC_BATCH_SIZE) {
                let extracted_batch: Vec<(&DiscoveredFile, String, bool)> = chunk
                    .par_iter()
                    .map(|f| {
                        if f.is_cloud_only || !f.kind.is_content_indexable() {
                            (f, String::new(), false)
                        } else {
                            match extract_document_cancellable(&f.path, &cancel_none) {
                                Ok(doc) => (f, doc.text, doc.is_scanned_pdf),
                                Err(_) => (f, String::new(), false),
                            }
                        }
                    })
                    .collect();

                upserted_count += self.commit_extracted_batch(
                    &root_key,
                    &root_display,
                    &extracted_batch,
                    file_index,
                    bigram_index,
                )?;
            }
        }

        Ok((upserted_count, removed_count))
    }

    /// Searches indexed document contents using SQLite directly (FTS5 v2 / LIKE / Regex).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn search_content(
        &self,
        roots: &[PathBuf],
        query: &SearchQuery,
        cancel: &Arc<AtomicBool>,
        max_results: usize,
    ) -> Result<Vec<SearchHit>, String> {
        self.search_content_with_bigram(roots, query, None, cancel, max_results)
    }

    /// Two-stage hybrid content search combining the in-memory `BigramIndex` (RoaringBitmap)
    /// with SQLite primary-key fetches and FTS5 v2 `bm25()` ranking:
    /// - 1–2 char Japanese queries (alone or mixed with 3+ char terms): Stage-1 RoaringBitmap
    ///   narrows candidates in < 1 ms, Stage-2 fetches only those `doc_id`s by primary key.
    /// - 3+ char queries with <= 120 candidates (or 0 candidates): Stage-1 + PK lookup.
    /// - 3+ char queries with > 120 candidates (or while `BigramIndex` is still warming up):
    ///   falls back to SQLite external-content FTS5 v2 `bm25()` + `snippet()`.
    pub fn search_content_with_bigram(
        &self,
        roots: &[PathBuf],
        query: &SearchQuery,
        bigram: Option<&BigramIndex>,
        cancel: &Arc<AtomicBool>,
        max_results: usize,
    ) -> Result<Vec<SearchHit>, String> {
        if roots.is_empty() || !query.has_text_criteria() || max_results == 0 {
            return Ok(Vec::new());
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }

        // Fast Stage-1 RoaringBitmap path for all non-regex queries once BigramIndex is ready
        if query.regex.is_none()
            && let Some(bi) = bigram
            && let Some(cand) = bi.query_candidates(roots, query)
        {
            if cand.total_candidates == 0 {
                return Ok(Vec::new());
            }
            let has_short_term = query
                .include_terms
                .iter()
                .any(|t| t.chars().count() < 3);
            if has_short_term
                || query.case_sensitive
                || query.is_or_query()
                || !query.path_filters.is_empty()
                || cand.total_candidates <= BIGRAM_DIRECT_PK_THRESHOLD
            {
                return self.search_content_by_doc_ids(&cand.doc_ids, query, cancel, max_results);
            }
            // High-cardinality pure >=3-char query: FTS5 v2 `bm25()` + `snippet()` avoids reading
            // hundreds of full document bodies and provides BM25 relevance ordering.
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

        // OR queries or case-sensitive queries falling back to SQLite use exact Rust verification
        // on metadata-filtered rows so semantics match Stage-1/Stage-2 100%.
        if query.regex.is_none() && (query.is_or_query() || query.case_sensitive) {
            return self.search_content_regex(&root_keys, query, now_secs, cancel, max_results);
        }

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

    /// Stage-2 search: fetches only candidate `doc_content.id` rows by primary key in small
    /// batches, verifies exact phrase/exclude rules, and generates section-aware snippets.
    pub fn search_content_by_doc_ids(
        &self,
        candidate_ids: &[u32],
        query: &SearchQuery,
        cancel: &AtomicBool,
        max_results: usize,
    ) -> Result<Vec<SearchHit>, String> {
        if candidate_ids.is_empty() || max_results == 0 {
            return Ok(Vec::new());
        }

        let mut hits: Vec<SearchHit> = Vec::with_capacity(candidate_ids.len().min(max_results));

        for chunk in candidate_ids.chunks(STAGE2_PK_BATCH_SIZE) {
            if cancel.load(Ordering::Relaxed) {
                return Ok(Vec::new());
            }

            let mut sql = String::from(
                "SELECT c.id, f.display_path, f.rel_path, f.filename, f.kind,
                        f.size, f.mtime_secs, f.is_scanned_pdf, c.content
                 FROM doc_content c
                 JOIN files f ON f.path = c.path
                 WHERE c.id IN (",
            );
            let mut params_vec: Vec<Value> = Vec::with_capacity(chunk.len());
            for (idx, &id) in chunk.iter().enumerate() {
                if idx > 0 {
                    sql.push(',');
                }
                sql.push('?');
                params_vec.push(Value::Integer(i64::from(id)));
            }
            sql.push(')');

            let mut stmt = self
                .conn
                .prepare(&sql)
                .map_err(|e| format!("prepare stage2 pk query: {e}"))?;
            let mut rows = stmt
                .query(params_from_iter(params_vec))
                .map_err(|e| format!("run stage2 pk query: {e}"))?;

            // Collect into small map to preserve candidate ordering (mtime DESC)
            let mut fetched: HashMap<u32, SearchHit> = HashMap::with_capacity(chunk.len());
            while let Some(row) = rows
                .next()
                .map_err(|e| format!("step stage2 pk query: {e}"))?
            {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(Vec::new());
                }
                let doc_id = row.get::<_, i64>(0).unwrap_or(0).max(0) as u32;
                let rel_path: String = row.get(2).unwrap_or_default();
                if !query.matches_path(&rel_path) {
                    continue;
                }
                let content: String = row.get(8).unwrap_or_default();
                if !matches_text_query(&content, query) {
                    continue;
                }
                let snippet = build_snippet(&content, query);
                let display_path: String = row.get(1).unwrap_or_default();
                let filename: String = row.get(3).unwrap_or_default();
                let kind_str: String = row.get(4).unwrap_or_default();
                let size = row.get::<_, i64>(5).unwrap_or(0).max(0) as u64;
                let mtime_secs: i64 = row.get(6).unwrap_or(0);
                let is_scanned_pdf = row.get::<_, i64>(7).unwrap_or(0) != 0;

                // Lightweight frequency boost (capped at +20) for ranking among Stage-2 hits
                let freq_boost = query
                    .highlight_regex
                    .as_ref()
                    .map_or(0, |re| re.find_iter(&content).take(10).count() as i32 * 2);

                fetched.insert(
                    doc_id,
                    SearchHit::new(
                        PathBuf::from(display_path),
                        rel_path,
                        filename,
                        FileKind::from_db_str(&kind_str),
                        size,
                        mtime_secs,
                        HitSource::Content,
                        snippet,
                        is_scanned_pdf,
                        65 + freq_boost,
                    ),
                );
            }

            for &id in chunk {
                if let Some(hit) = fetched.remove(&id) {
                    hits.push(hit);
                    if hits.len() >= max_results {
                        return Ok(hits);
                    }
                }
            }
        }

        Ok(hits)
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

fn discover_files_in_root(
    root: &Path,
    walk_target: &Path,
    respect_gitignore: bool,
    cancel: &Arc<AtomicBool>,
) -> Vec<DiscoveredFile> {
    let discovered: Mutex<Vec<DiscoveredFile>> = Mutex::new(Vec::new());
    let cancel_walk = Arc::clone(cancel);
    let root_owned = root.to_path_buf();

    let mut builder = WalkBuilder::new(walk_target);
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
                return !EXCLUDED_DIR_NAMES.contains(&name);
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
            if let Some(df) = discovered_from_meta(&root_ref, &path, &meta) {
                local_batch.local.push(df);
            }
            ignore::WalkState::Continue
        })
    });

    discovered.into_inner().unwrap_or_default()
}

fn discovered_from_meta(
    root: &Path,
    path: &Path,
    meta: &std::fs::Metadata,
) -> Option<DiscoveredFile> {
    let is_cloud_only = is_cloud_only_metadata(meta);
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
    let kind = FileKind::from_path(path);
    let key = normalize_path_key(path);
    let rel_path = relative_display(root, path);

    Some(DiscoveredFile {
        key,
        path: path.to_path_buf(),
        rel_path,
        filename,
        ext,
        kind,
        size,
        mtime_secs,
        is_cloud_only,
    })
}

fn update_file_index(shared: &Arc<RwLock<Arc<FileIndex>>>, f: impl FnOnce(&mut FileIndex)) {
    let mut guard = shared.write().unwrap_or_else(|e| e.into_inner());
    let inner = Arc::make_mut(&mut *guard);
    f(inner);
}

fn update_bigram_index(
    shared: &Arc<RwLock<Option<Arc<BigramIndex>>>>,
    f: impl FnOnce(&mut BigramIndex),
) {
    let mut guard = shared.write().unwrap_or_else(|e| e.into_inner());
    if let Some(ref mut arc) = *guard {
        let inner = Arc::make_mut(arc);
        f(inner);
    }
}

/// Initializes a brand-new v2 schema or safely migrates a v1 database to v2 external-content FTS5.
fn ensure_schema_v2(conn: &mut Connection) -> Result<(), String> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);
    if version >= SCHEMA_VERSION {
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

    if migrate_v1_to_v2(conn).is_ok() {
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

    let (size_min, size_max) = query.resolved_size_bounds();
    if let Some(min_s) = size_min {
        sql.push_str(" AND f.size >= ?");
        params_vec.push(Value::Integer(min_s.min(i64::MAX as u64) as i64));
    }
    if let Some(max_s) = size_max {
        sql.push_str(" AND f.size <= ?");
        params_vec.push(Value::Integer(max_s.min(i64::MAX as u64) as i64));
    }

    let (mtime_min, mtime_max) = query.resolved_mtime_bounds(now_secs);
    if let Some(min_t) = mtime_min {
        sql.push_str(" AND f.mtime_secs >= ?");
        params_vec.push(Value::Integer(min_t));
    }
    if let Some(max_t) = mtime_max {
        sql.push_str(" AND f.mtime_secs <= ?");
        params_vec.push(Value::Integer(max_t));
    }

    for pf in &query.path_filters {
        sql.push_str(" AND lower(replace(f.rel_path, '\\', '/')) LIKE ? ESCAPE '\\'");
        params_vec.push(Value::Text(format!("%{}%", escape_like(pf))));
    }
}

fn bm25_to_score(rank: f64) -> i32 {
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
// Resident DB Worker Pool + In-Memory Indexes (B1/B3) + Realtime Watcher (B2)
// ============================================================================

/// Incremental batch streamed from the resident search worker back to the UI.
pub enum SearchBatch {
    Filename(Vec<SearchHit>),
    Final(Vec<SearchHit>),
}

/// Asynchronous notifications pushed to the UI when background indexing or the
/// realtime filesystem watcher updates the in-memory & SQLite indexes.
#[derive(Debug, Clone)]
pub enum DbEvent {
    IndexUpdated {
        stats: IndexStats,
        /// `true` when changes came from the realtime watcher or progressive initial sync
        /// so the UI should refresh active search results seamlessly.
        trigger_refresh: bool,
    },
    IndexProgress(IndexProgress),
}

enum WriterCmd {
    SyncFolders {
        roots: Vec<PathBuf>,
        respect_gitignore: bool,
        cancel: Arc<AtomicBool>,
        reply: async_channel::Sender<Result<(IndexStats, usize, usize), String>>,
    },
    ApplyWatcherBatch(WatchBatch),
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

/// Handle to resident SQLite worker threads, lock-free in-memory SoA `FileIndex` (B1),
/// Japanese 1–2 char `BigramIndex` (B3), and realtime `FolderWatcher` (B2).
#[derive(Clone)]
pub struct DbService {
    writer_tx: async_channel::Sender<WriterCmd>,
    search_tx: async_channel::Sender<SearchCmd>,
    preview_tx: async_channel::Sender<PreviewCmd>,
    events_rx: async_channel::Receiver<DbEvent>,
    shutdown_flag: Arc<AtomicBool>,
    watcher: Arc<Mutex<Option<FolderWatcher>>>,
    worker_handles: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
}

impl DbService {
    /// Spawns resident workers, background in-memory index loaders, and the realtime watcher.
    /// Does not block the UI thread on SQLite I/O or index loading.
    pub fn spawn(db_path: PathBuf) -> Self {
        Self::spawn_with_debounce(db_path, Duration::from_millis(DEFAULT_WATCH_DEBOUNCE_MS))
    }

    pub fn spawn_with_debounce(db_path: PathBuf, watch_debounce: Duration) -> Self {
        let init_latch = Arc::new(DbInitLatch::new());
        let file_index_ready = Arc::new(DbInitLatch::new());
        let shutdown_flag = Arc::new(AtomicBool::new(false));

        let shared_file_index: Arc<RwLock<Arc<FileIndex>>> =
            Arc::new(RwLock::new(Arc::new(FileIndex::new())));
        let shared_bigram_index: Arc<RwLock<Option<Arc<BigramIndex>>>> =
            Arc::new(RwLock::new(None));

        let (writer_tx, writer_rx) = async_channel::unbounded::<WriterCmd>();
        let (search_tx, search_rx) = async_channel::unbounded::<SearchCmd>();
        let (preview_tx, preview_rx) = async_channel::unbounded::<PreviewCmd>();
        let (events_tx, events_rx) = async_channel::unbounded::<DbEvent>();
        let mut worker_handles = Vec::with_capacity(3);

        // 1. Resident Writer Thread:
        //    - Opens/migrates SQLite v2
        //    - Loads compact SoA FileIndex -> signals `file_index_ready` immediately
        //    - Streams BigramIndex in parallel batches (never duplicates full bodies)
        //    - Processes folder syncs, realtime watcher batches, root removal, and cache clear
        {
            let path = db_path.clone();
            let latch = Arc::clone(&init_latch);
            let fi_ready = Arc::clone(&file_index_ready);
            let fi_shared = Arc::clone(&shared_file_index);
            let bi_shared = Arc::clone(&shared_bigram_index);
            let ev_tx = events_tx.clone();
            let stop_flag = Arc::clone(&shutdown_flag);

            if let Ok(handle) = std::thread::Builder::new()
                .name("db-writer".into())
                .spawn(move || {
                    let mut db = match IndexDb::open(&path) {
                        Ok(d) => {
                            latch.signal(Ok(()));
                            Some(d)
                        }
                        Err(e) => {
                            latch.signal(Err(e.clone()));
                            fi_ready.signal(Err(e));
                            None
                        }
                    };

                    // Populate in-memory FileIndex first so filename search is ready within ms
                    if let Some(ref conn) = db {
                        match conn.load_file_index() {
                            Ok(fi) => {
                                let has_files = !fi.is_empty();
                                {
                                    let mut guard =
                                        fi_shared.write().unwrap_or_else(|e| e.into_inner());
                                    *guard = Arc::new(fi);
                                }
                                fi_ready.signal(Ok(()));
                                if has_files {
                                    let _ = ev_tx.try_send(DbEvent::IndexUpdated {
                                        stats: conn.stats(),
                                        trigger_refresh: false,
                                    });
                                }
                            }
                            Err(e) => {
                                eprintln!(
                                    "[{}] warning: failed to load FileIndex: {e}",
                                    crate::app_meta::APP_DISPLAY_EN
                                );
                                fi_ready.signal(Ok(()));
                            }
                        }

                        // Populate in-memory BigramIndex asynchronously (streaming, cancellable)
                        if !stop_flag.load(Ordering::Relaxed) {
                            match conn.load_bigram_index(&stop_flag) {
                                Ok(bi) => {
                                    let mut guard =
                                        bi_shared.write().unwrap_or_else(|e| e.into_inner());
                                    *guard = Some(Arc::new(bi));
                                }
                                Err(e) => {
                                    eprintln!(
                                        "[{}] warning: failed to load BigramIndex: {e}",
                                        crate::app_meta::APP_DISPLAY_EN
                                    );
                                    let mut guard =
                                        bi_shared.write().unwrap_or_else(|e| e.into_inner());
                                    *guard = Some(Arc::new(BigramIndex::new()));
                                }
                            }
                        }
                    }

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
                                        let ev_progress = ev_tx.clone();
                                        let progress_cb = |progress: IndexProgress, committed: bool| {
                                            let stats = progress.stats.clone();
                                            let _ = ev_progress.try_send(DbEvent::IndexProgress(progress));
                                            if committed {
                                                let _ = ev_progress.try_send(DbEvent::IndexUpdated {
                                                    stats,
                                                    trigger_refresh: true,
                                                });
                                            }
                                        };
                                        for root in &roots {
                                            if cancel.load(Ordering::Relaxed)
                                                || stop_flag.load(Ordering::Relaxed)
                                            {
                                                break;
                                            }
                                            if let Ok(summary) = conn.sync_folder_with_indexes(
                                                root,
                                                respect_gitignore,
                                                &cancel,
                                                Some(&fi_shared),
                                                Some(&bi_shared),
                                                Some(&progress_cb),
                                            ) {
                                                total_scanned += summary.scanned;
                                                total_extracted += summary.extracted;
                                            }
                                        }
                                        Ok((conn.stats(), total_scanned, total_extracted))
                                    }
                                    None => {
                                        Err(format!("failed to open index db: {}", path.display()))
                                    }
                                };
                                let _ = reply.send_blocking(res);
                            }
                            WriterCmd::ApplyWatcherBatch(batch) => {
                                if stop_flag.load(Ordering::Relaxed) {
                                    continue;
                                }
                                if db.is_none() {
                                    db = IndexDb::open(&path).ok();
                                }
                                if let Some(conn) = db.as_mut()
                                    && let Ok((upserted, removed)) = conn.apply_watcher_batch(
                                        &batch,
                                        Some(&fi_shared),
                                        Some(&bi_shared),
                                    )
                                    && (upserted > 0 || removed > 0)
                                {
                                    let _ = ev_tx.try_send(DbEvent::IndexUpdated {
                                        stats: conn.stats(),
                                        trigger_refresh: true,
                                    });
                                }
                            }
                            WriterCmd::RemoveRoot { root, reply } => {
                                if db.is_none() {
                                    db = IndexDb::open(&path).ok();
                                }
                                let root_key = normalize_path_key(&root);
                                let stats = db
                                    .as_mut()
                                    .map(|conn| {
                                        let _ = conn.remove_root(&root);
                                        update_file_index(&fi_shared, |idx| {
                                            idx.remove_root_key(&root_key);
                                        });
                                        update_bigram_index(&bi_shared, |idx| {
                                            idx.remove_root_key(&root_key);
                                        });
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
                                    Some(conn) => conn.clear_all().map(|()| {
                                        update_file_index(&fi_shared, FileIndex::clear);
                                        update_bigram_index(&bi_shared, BigramIndex::clear);
                                        conn.stats()
                                    }),
                                    None => {
                                        Err(format!("failed to open index db: {}", path.display()))
                                    }
                                };
                                let _ = reply.send_blocking(res);
                            }
                            WriterCmd::Shutdown => break,
                        }
                    }
                })
            {
                worker_handles.push(handle);
            }
        }

        // 2. Resident Search Reader Thread (ZERO WalkBuilder disk scan! Lock-free SoA + Bigram + SQLite)
        {
            let path = db_path.clone();
            let latch = Arc::clone(&init_latch);
            let fi_ready = Arc::clone(&file_index_ready);
            let fi_shared = Arc::clone(&shared_file_index);
            let bi_shared = Arc::clone(&shared_bigram_index);

            if let Ok(handle) = std::thread::Builder::new()
                .name("db-search-reader".into())
                .spawn(move || {
                    let mut db_opt: Option<IndexDb> = None;
                    while let Ok(cmd) = search_rx.recv_blocking() {
                        match cmd {
                            SearchCmd::HybridSearch {
                                roots,
                                query,
                                cancel,
                                max_results,
                                reply,
                            } => {
                                if cancel.load(Ordering::Relaxed) {
                                    continue;
                                }

                                // Ensure initial FileIndex snapshot from SQLite has loaded
                                let _ = fi_ready.wait();
                                if cancel.load(Ordering::Relaxed) {
                                    continue;
                                }

                                // Stage 1 (B1): Ultra-fast lock-free in-memory SoA filename search (< 2ms / 100k)
                                let filename_hits = if query.scope != SearchScope::Content {
                                    let fi_snap = {
                                        let guard =
                                            fi_shared.read().unwrap_or_else(|e| e.into_inner());
                                        Arc::clone(&*guard)
                                    };
                                    fi_snap.search(&roots, &query, &cancel, max_results)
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

                                // Stage 2 (B3 + FTS5 v2): Lock-free BigramIndex RoaringBitmap + SQLite PK/FTS5
                                let bi_snap = {
                                    let guard =
                                        bi_shared.read().unwrap_or_else(|e| e.into_inner());
                                    guard.as_ref().map(Arc::clone)
                                };

                                let content_hits = db_opt
                                    .as_ref()
                                    .and_then(|db| {
                                        db.search_content_with_bigram(
                                            &roots,
                                            &query,
                                            bi_snap.as_deref(),
                                            &cancel,
                                            max_results,
                                        )
                                        .ok()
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
                })
            {
                worker_handles.push(handle);
            }
        }

        // 3. Resident Preview & Stats Reader Thread (`PRAGMA query_only = ON`)
        {
            let path = db_path;
            let latch = Arc::clone(&init_latch);
            if let Ok(handle) = std::thread::Builder::new()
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
                })
            {
                worker_handles.push(handle);
            }
        }

        // 4. Realtime Filesystem Watcher (B2: `notify` / `ReadDirectoryChangesW`)
        let writer_for_watcher = writer_tx.clone();
        let watcher = FolderWatcher::spawn(watch_debounce, move |batch| {
            let _ = writer_for_watcher.send_blocking(WriterCmd::ApplyWatcherBatch(batch));
        });

        Self {
            writer_tx,
            search_tx,
            preview_tx,
            events_rx,
            shutdown_flag,
            watcher: Arc::new(Mutex::new(Some(watcher))),
            worker_handles: Arc::new(Mutex::new(worker_handles)),
        }
    }

    /// Returns a receiver for asynchronous index update notifications (watcher & progressive sync).
    pub fn events_receiver(&self) -> async_channel::Receiver<DbEvent> {
        self.events_rx.clone()
    }

    /// Reconfigures the realtime OS watcher whenever enabled folders or `.gitignore` setting change.
    pub fn configure_watcher(&self, roots: Vec<PathBuf>, respect_gitignore: bool) {
        if let Ok(guard) = self.watcher.lock()
            && let Some(ref w) = *guard
        {
            w.reconfigure(roots, respect_gitignore);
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
        cancel: Arc<AtomicBool>,
        max_results: usize,
    ) -> async_channel::Receiver<SearchBatch> {
        let (tx, rx) = async_channel::unbounded();
        let _ = self.search_tx.send_blocking(SearchCmd::HybridSearch {
            roots,
            query: Box::new(query),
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

    /// Cleanly stops the realtime watcher and all resident worker threads (zero leaked threads).
    pub fn shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.watcher.lock()
            && let Some(mut w) = guard.take()
        {
            w.shutdown();
        }
        let _ = self.writer_tx.send_blocking(WriterCmd::Shutdown);
        let _ = self.search_tx.send_blocking(SearchCmd::Shutdown);
        let _ = self.preview_tx.send_blocking(PreviewCmd::Shutdown);
    }

    /// Stops all resident DB threads and joins them so SQLite file handles (`index.db`,
    /// `-wal`, `-shm`) are completely released before deleting the data directory.
    pub fn shutdown_and_wait(&self) {
        self.shutdown();
        let handles = if let Ok(mut guard) = self.worker_handles.lock() {
            std::mem::take(&mut *guard)
        } else {
            Vec::new()
        };
        for handle in handles {
            let _ = handle.join();
        }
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
    use std::time::Instant;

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

        let s1 = db.sync_folder(work.path(), true, &cancel).unwrap();
        assert_eq!(s1.scanned, 2);
        assert_eq!(s1.extracted, 2);
        assert_eq!(s1.skipped, 0);
        assert_eq!(db.stats().indexed_docs, 2);

        let s2 = db.sync_folder(work.path(), true, &cancel).unwrap();
        assert_eq!(s2.scanned, 2);
        assert_eq!(s2.extracted, 0);
        assert_eq!(s2.skipped, 2);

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
        assert!(!is_cloud_only_attributes(0x0000_0020));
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
            "常駐ワーカーテストの本文データです。電源 ノイズ対策の確認。",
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

        // Filename search (purely from in-memory FileIndex, zero WalkBuilder!)
        let q_fn = parse_query(
            "guide",
            false,
            SearchScope::Filename,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let rx_fn =
            service.start_hybrid_search(vec![work.path().to_path_buf()], q_fn, Arc::clone(&cancel), 20);
        let mut fn_hits = Vec::new();
        while let Ok(batch) = rx_fn.recv_blocking() {
            if let SearchBatch::Final(hits) = batch {
                fn_hits = hits;
            }
        }
        assert_eq!(fn_hits.len(), 1);
        assert_eq!(fn_hits[0].filename, "guide.txt");

        // Mixed 2-char + 5-char Japanese content search via BigramIndex + Stage 2
        let q_mix = parse_query(
            "電源 ノイズ対策",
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
            q_mix,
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

        let broken_path = db_dir.path().join("broken.db");
        {
            let conn = Connection::open(&broken_path).unwrap();
            conn.execute_batch("CREATE TABLE doc_content (weird_col INT);")
                .unwrap();
        }
        let recovered = IndexDb::open(&broken_path).unwrap();
        assert_eq!(recovered.stats().total_files, 0);
    }

    #[test]
    fn in_memory_and_sqlite_sync_consistency_across_add_update_delete_and_mixed_queries() {
        let work = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("consistency.db");

        std::fs::write(work.path().join(".gitignore"), "ignored_sub/\n*.tmp\n").unwrap();
        std::fs::create_dir_all(work.path().join(".git")).unwrap();
        std::fs::create_dir_all(work.path().join("ignored_sub")).unwrap();
        std::fs::write(work.path().join("ignored_sub/skip.md"), "電源 秘密").unwrap();
        std::fs::write(work.path().join("draft.tmp"), "電源 一時").unwrap();
        std::fs::write(
            work.path().join("power_spec.md"),
            "[P.1]\n電源回路の設計基準とノイズ対策マニュアル",
        )
        .unwrap();
        std::fs::write(
            work.path().join("thermal.txt"),
            "熱設計ガイド 放熱フィンと筐体温度解析",
        )
        .unwrap();

        let service = DbService::spawn(db_path.clone());
        let cancel = Arc::new(AtomicBool::new(false));

        let (stats, scanned, extracted) = service
            .start_sync_folders(vec![work.path().to_path_buf()], true, Arc::clone(&cancel))
            .recv_blocking()
            .unwrap()
            .unwrap();
        // .gitignore + power_spec.md + thermal.txt (ignored_sub and .tmp excluded)
        assert_eq!(scanned, 3);
        assert_eq!(extracted, 2);
        assert_eq!(stats.total_files, 3);

        let run_search = |raw: &str, scope: SearchScope, kind: FileKind| -> Vec<SearchHit> {
            let q = parse_query(
                raw,
                false,
                scope,
                kind,
                DateFilter::Any,
                SizeFilter::Any,
                "",
            )
            .unwrap();
            let rx = service.start_hybrid_search(
                vec![work.path().to_path_buf()],
                q,
                Arc::clone(&cancel),
                50,
            );
            let mut out = Vec::new();
            while let Ok(b) = rx.recv_blocking() {
                if let SearchBatch::Final(h) = b {
                    out = h;
                }
            }
            out
        };

        // 1-char Japanese ("熱")
        let h1 = run_search("熱", SearchScope::Content, FileKind::All);
        assert_eq!(h1.len(), 1);
        assert_eq!(h1[0].filename, "thermal.txt");

        // Mixed 2-char + 5-char ("電源 ノイズ対策") with [P.1] section snippet
        let h2 = run_search("電源 ノイズ対策", SearchScope::Content, FileKind::Text);
        assert_eq!(h2.len(), 1);
        assert_eq!(h2[0].filename, "power_spec.md");
        assert!(h2[0].snippet.as_deref().unwrap_or("").starts_with("[P.1]"));

        // Modify power_spec.md (remove ノイズ対策, add 図面) and resync
        std::fs::write(
            work.path().join("power_spec.md"),
            "電源回路の図面Rev4更新メモ",
        )
        .unwrap();
        let _ = service
            .start_sync_folders(vec![work.path().to_path_buf()], true, Arc::clone(&cancel))
            .recv_blocking()
            .unwrap()
            .unwrap();
        assert!(run_search("電源 ノイズ対策", SearchScope::Content, FileKind::All).is_empty());
        assert_eq!(
            run_search("電源 図面", SearchScope::Content, FileKind::All).len(),
            1
        );

        // Delete thermal.txt and resync
        std::fs::remove_file(work.path().join("thermal.txt")).unwrap();
        let _ = service
            .start_sync_folders(vec![work.path().to_path_buf()], true, Arc::clone(&cancel))
            .recv_blocking()
            .unwrap()
            .unwrap();
        assert!(run_search("熱", SearchScope::Content, FileKind::All).is_empty());
        assert!(run_search("thermal", SearchScope::Filename, FileKind::All).is_empty());

        // Remove root -> both FileIndex and BigramIndex cleared
        let _ = service
            .remove_root(work.path().to_path_buf())
            .recv_blocking()
            .unwrap();
        assert!(run_search("power", SearchScope::Filename, FileKind::All).is_empty());
        assert!(run_search("図面", SearchScope::Content, FileKind::All).is_empty());

        service.shutdown();

        // Cold restart loads persisted DB state cleanly
        let service2 = DbService::spawn(db_path);
        let stats2 = service2.fetch_stats().recv_blocking().unwrap();
        assert_eq!(stats2.total_files, 0);
        service2.shutdown();
    }

    #[test]
    fn realtime_notify_watcher_integration_create_modify_delete() {
        let work = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("watcher_integration.db");

        std::fs::write(work.path().join("initial.md"), "初期ドキュメント").unwrap();

        let service = DbService::spawn_with_debounce(db_path, Duration::from_millis(120));
        let events_rx = service.events_receiver();
        let cancel = Arc::new(AtomicBool::new(false));

        // Initial sync + enable realtime watcher
        let _ = service
            .start_sync_folders(vec![work.path().to_path_buf()], true, Arc::clone(&cancel))
            .recv_blocking()
            .unwrap()
            .unwrap();
        service.configure_watcher(vec![work.path().to_path_buf()], true);
        // Drain initial sync notifications and let OS watcher settle
        while events_rx.try_recv().is_ok() {}
        std::thread::sleep(Duration::from_millis(150));

        let search_now = |raw: &str, scope: SearchScope| -> Vec<SearchHit> {
            let q = parse_query(
                raw,
                false,
                scope,
                FileKind::All,
                DateFilter::Any,
                SizeFilter::Any,
                "",
            )
            .unwrap();
            let rx = service.start_hybrid_search(
                vec![work.path().to_path_buf()],
                q,
                Arc::clone(&cancel),
                20,
            );
            let mut out = Vec::new();
            while let Ok(b) = rx.recv_blocking() {
                if let SearchBatch::Final(h) = b {
                    out = h;
                }
            }
            out
        };

        let wait_for_event = || {
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                if events_rx.try_recv().is_ok() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            false
        };

        // 1. CREATE file -> automatic filename + 2-char Japanese content hit with ZERO manual rescan!
        let live_path = work.path().join("realtime_power.md");
        std::fs::write(&live_path, "リアルタイム自動追従: 電源 設計ノート").unwrap();
        assert!(wait_for_event(), "watcher did not emit event on file create");

        let created_fn = search_now("realtime_power", SearchScope::Filename);
        assert_eq!(created_fn.len(), 1);
        let created_body = search_now("電源", SearchScope::Content);
        assert_eq!(created_body.len(), 1);
        assert_eq!(created_body[0].filename, "realtime_power.md");

        // 2. MODIFY file -> old content removed, new 2-char content ("図面") immediately searchable
        std::thread::sleep(Duration::from_millis(80));
        std::fs::write(&live_path, "改訂後コンテンツ: 図面 チェック完了です").unwrap();
        assert!(wait_for_event(), "watcher did not emit event on file modify");

        assert!(search_now("電源", SearchScope::Content).is_empty());
        let mod_body = search_now("図面", SearchScope::Content);
        assert_eq!(mod_body.len(), 1);

        // 3. DELETE file -> automatically evicted from both FileIndex and BigramIndex
        std::thread::sleep(Duration::from_millis(80));
        std::fs::remove_file(&live_path).unwrap();
        assert!(wait_for_event(), "watcher did not emit event on file delete");

        assert!(search_now("realtime_power", SearchScope::Filename).is_empty());
        assert!(search_now("図面", SearchScope::Content).is_empty());

        service.shutdown();
    }

    #[test]
    fn benchmark_10k_japanese_docs_end_to_end_2char_and_not_under_5ms() {
        const N: usize = 10_000;
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("bench_10k.db");
        let root = PathBuf::from(r"C:\BenchCorpDocs");
        let root_key = normalize_path_key(&root);

        let mut db = IndexDb::open(&db_path).unwrap();
        let topics = [
            "機械加工公差と表面粗さ仕様書 アルミニウム筐体設計チェックリスト 製造工程表",
            "ファームウェア通信プロトコル CANバス フレーム定義と再送制御シーケンス仕様",
            "品質保証工程監査レポート 検査治具キャリブレーション履歴とトレーサビリティ記録",
            "生産計画とサプライチェーン在庫管理 部品調達リードタイム表および調達ガイド",
            "顧客サポートFAQ ソフトウェア更新手順とログ収集方法 運用保守マニュアル",
            "光学センサ校正データ 測定環境温度湿度ログ解析結果と校正証明書一覧",
        ];

        // Bulk-populate 10,000 Japanese documents directly into SQLite v2
        let tx = db.conn.transaction().unwrap();
        {
            let mut ins_file = tx
                .prepare(
                    "INSERT INTO files (root, path, display_path, rel_path, filename, ext, kind, size, mtime_secs, is_scanned_pdf, has_content, indexed_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 1, 1750000000)",
                )
                .unwrap();
            let mut ins_content = tx
                .prepare("INSERT INTO doc_content (path, filename, content) VALUES (?1, ?2, ?3)")
                .unwrap();

            for i in 1..=N {
                let is_pdf = i % 5 == 0;
                let ext = if is_pdf { "pdf" } else { "md" };
                let kind = if is_pdf { "pdf" } else { "text" };
                let fname = format!("doc_{i:05}.{ext}");
                let rel = format!("dept_{:02}/{fname}", i % 40);
                let display = format!(r"C:\BenchCorpDocs\dept_{:02}\{fname}", i % 40);
                let path_key = normalize_path_key(Path::new(&display));

                let mut body = format!(
                    "[P.1]\n文書番号 DOC-{i:05}\n{}\n",
                    topics[i % topics.len()]
                );
                if i % 200 == 0 {
                    // 50 docs contain 電源 + 回路
                    body.push_str("第2章 電源回路のDC-DCコンバータ設計基準およびリップル評価。\n");
                    if i % 400 == 0 {
                        // 25 of them also contain 旧版
                        body.push_str("注記: 旧版ドラフト資料のため参考扱い。\n");
                    }
                }
                if i % 250 == 0 {
                    // 40 docs contain 図面 + ノイズ対策
                    body.push_str("図面改訂履歴とEMCノイズ対策フィルタ定数一覧。\n");
                }

                ins_file
                    .execute(params![
                        root_key,
                        path_key,
                        display,
                        rel,
                        fname,
                        ext,
                        kind,
                        body.len() as i64,
                        1_750_000_000i64 + i as i64,
                    ])
                    .unwrap();
                ins_content.execute(params![path_key, fname, body]).unwrap();
            }
        }
        tx.commit().unwrap();

        let ro_db = IndexDb::open_readonly(&db_path).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let t_load = Instant::now();
        let bigram = ro_db.load_bigram_index(&cancel).unwrap();
        let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
        let mem_mb = bigram.estimated_memory_bytes() as f64 / (1024.0 * 1024.0);
        assert_eq!(bigram.doc_count(), N);
        eprintln!("[BENCH B3] 10k docs SQLite->BigramIndex load = {load_ms:.1} ms, est memory = {mem_mb:.2} MB");

        // 1. 2-char Japanese query ("電源")
        let q_dengen = parse_query(
            "電源",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let _ = ro_db
            .search_content_with_bigram(std::slice::from_ref(&root), &q_dengen, Some(&bigram), &cancel, 400)
            .unwrap();
        let runs = 10;
        let t0 = Instant::now();
        let mut hits_dengen = Vec::new();
        for _ in 0..runs {
            hits_dengen = ro_db
                .search_content_with_bigram(std::slice::from_ref(&root), &q_dengen, Some(&bigram), &cancel, 400)
                .unwrap();
        }
        let ms_dengen = t0.elapsed().as_secs_f64() * 1000.0 / runs as f64;
        assert_eq!(hits_dengen.len(), 50);

        // 2. Multi-term 2-char AND + NOT query ("電源 回路 -旧版")
        let q_and_not = parse_query(
            "電源 回路 -旧版",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let _ = ro_db
            .search_content_with_bigram(std::slice::from_ref(&root), &q_and_not, Some(&bigram), &cancel, 400)
            .unwrap();
        let t1 = Instant::now();
        let mut hits_and_not = Vec::new();
        for _ in 0..runs {
            hits_and_not = ro_db
                .search_content_with_bigram(std::slice::from_ref(&root), &q_and_not, Some(&bigram), &cancel, 400)
                .unwrap();
        }
        let ms_and_not = t1.elapsed().as_secs_f64() * 1000.0 / runs as f64;
        assert_eq!(hits_and_not.len(), 25);

        // 3. Mixed 2-char + 5-char query ("図面 ノイズ対策")
        let q_mixed = parse_query(
            "図面 ノイズ対策",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let _ = ro_db
            .search_content_with_bigram(std::slice::from_ref(&root), &q_mixed, Some(&bigram), &cancel, 400)
            .unwrap();
        let t2 = Instant::now();
        let mut hits_mixed = Vec::new();
        for _ in 0..runs {
            hits_mixed = ro_db
                .search_content_with_bigram(std::slice::from_ref(&root), &q_mixed, Some(&bigram), &cancel, 400)
                .unwrap();
        }
        let ms_mixed = t2.elapsed().as_secs_f64() * 1000.0 / runs as f64;
        assert_eq!(hits_mixed.len(), 40);

        eprintln!(
            "[BENCH B3 E2E] 10k docs: '電源'={ms_dengen:.3} ms (50 hits), '電源 回路 -旧版'={ms_and_not:.3} ms (25 hits), '図面 ノイズ対策'={ms_mixed:.3} ms (40 hits)"
        );

        #[cfg(not(debug_assertions))]
        {
            assert!(
                ms_dengen < 5.0,
                "'電源' took {ms_dengen:.3} ms, expected < 5.0 ms"
            );
            assert!(
                ms_and_not < 5.0,
                "'電源 回路 -旧版' took {ms_and_not:.3} ms, expected < 5.0 ms"
            );
            assert!(
                ms_mixed < 5.0,
                "'図面 ノイズ対策' took {ms_mixed:.3} ms, expected < 5.0 ms"
            );
        }
    }

    #[test]
    fn content_search_supports_or_path_size_modified_and_case_sensitive() {
        use crate::core::search::parse_query_with_options;

        let work = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("ext_syntax.db");

        std::fs::create_dir_all(work.path().join("hardware")).unwrap();
        std::fs::create_dir_all(work.path().join("firmware")).unwrap();
        std::fs::write(
            work.path().join("hardware/power.md"),
            "DC-DC PowerRail specification and 電源設計 checklist",
        )
        .unwrap();
        std::fs::write(
            work.path().join("firmware/driver.rs"),
            "fn init_powerrail() { /* lower case powerrail and 熱制御 */ }",
        )
        .unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let mut db = IndexDb::open(&db_path).unwrap();
        db.sync_folder(work.path(), true, &cancel).unwrap();
        let ro_db = IndexDb::open_readonly(&db_path).unwrap();
        let bigram = ro_db.load_bigram_index(&cancel).unwrap();

        // OR + path: in content search (with BigramIndex AND direct SQLite fallback)
        let q_or = parse_query(
            "電源 | 熱制御",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_bi = ro_db
            .search_content_with_bigram(&[work.path().to_path_buf()], &q_or, Some(&bigram), &cancel, 20)
            .unwrap();
        assert_eq!(hits_bi.len(), 2);
        let hits_sql = ro_db
            .search_content(&[work.path().to_path_buf()], &q_or, &cancel, 20)
            .unwrap();
        assert_eq!(hits_sql.len(), 2);

        // path:hardware narrows to 1 file
        let q_path = parse_query(
            "電源 | 熱制御 path:hardware",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_path = ro_db
            .search_content_with_bigram(&[work.path().to_path_buf()], &q_path, Some(&bigram), &cancel, 20)
            .unwrap();
        assert_eq!(hits_path.len(), 1);
        assert_eq!(hits_path[0].filename, "power.md");

        // Case-sensitive (Aa) distinguishes PowerRail vs powerrail
        let q_cs = parse_query_with_options(
            "PowerRail",
            false,
            true,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_cs = ro_db
            .search_content_with_bigram(&[work.path().to_path_buf()], &q_cs, Some(&bigram), &cancel, 20)
            .unwrap();
        assert_eq!(hits_cs.len(), 1);
        assert_eq!(hits_cs[0].filename, "power.md");

        // size:<1kb + modified:today
        let q_size_mod = parse_query(
            "PowerRail size:<1kb modified:today",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_sm = ro_db
            .search_content_with_bigram(&[work.path().to_path_buf()], &q_size_mod, Some(&bigram), &cancel, 20)
            .unwrap();
        assert_eq!(hits_sm.len(), 2);
    }
}
