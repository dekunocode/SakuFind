use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use memchr::memmem::Finder;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHasher};
use smallvec::SmallVec;

use crate::core::search::SearchQuery;
use crate::core::types::{FileKind, HitSource, SearchHit, normalize_path_key};

const FLAG_ALIVE: u8 = 1 << 0;
const FLAG_SCANNED_PDF: u8 = 1 << 1;
const FLAG_HAS_CONTENT: u8 = 1 << 2;

/// Minimum entry count before switching from sequential scan to rayon parallel chunk scan.
const PARALLEL_THRESHOLD: usize = 16_384;
/// Chunk size per rayon task (balances cache locality, cancel granularity, and low overhead).
const SCAN_CHUNK_SIZE: usize = 4_096;

/// Input record used to insert or update a file inside `FileIndex`.
#[derive(Debug, Clone)]
pub struct FileIndexRecord {
    pub root_key: String,
    pub root_display: String,
    pub path_key: String,
    pub rel_path: String,
    pub ext: String,
    pub kind: FileKind,
    pub size: u64,
    pub mtime_secs: i64,
    pub is_scanned_pdf: bool,
    pub has_content: bool,
}

/// Compact Structure-of-Arrays (SoA) in-memory filename & metadata index.
///
/// Designed for ~15–25 MB footprint at 100,000 files and < 2 ms search latency via
/// cache-friendly column pre-filtering, SIMD `memchr::memmem` matching, rayon parallel
/// chunk scanning, and deferred `SearchHit` materialization for only the top-K winners.
#[derive(Clone)]
pub struct FileIndex {
    roots_key: Vec<String>,
    roots_display: Vec<String>,
    root_to_id: FxHashMap<String, u16>,

    exts: Vec<String>,
    ext_to_id: FxHashMap<String, u16>,

    /// Contiguous UTF-8 buffer of original display `rel_path` (`/`-separated).
    rel_buf: Vec<u8>,
    /// Start byte offset of each entry in `rel_buf` (len = entries + 1).
    rel_off: Vec<u32>,

    /// Contiguous UTF-8 buffer of lowercased `rel_path` for SIMD case-insensitive search.
    rel_lc_buf: Vec<u8>,
    /// Start byte offset of each entry in `rel_lc_buf` (len = entries + 1).
    rel_lc_off: Vec<u32>,

    /// Byte offset of filename start inside `rel_path` (`u16::MAX` sentinel falls back to `rfind('/')`).
    fname_start: Vec<u16>,
    /// Byte offset of filename start inside `rel_path_lc`.
    fname_lc_start: Vec<u16>,

    sizes: Vec<u64>,
    mtimes: Vec<i64>,
    kinds: Vec<u8>,
    root_ids: Vec<u16>,
    ext_ids: Vec<u16>,
    flags: Vec<u8>,

    /// 64-bit hash of normalized path key -> entry indices for O(1) incremental upsert/delete.
    path_index: FxHashMap<u64, SmallVec<[u32; 1]>>,
    live_count: usize,
    dead_count: usize,
}

impl Default for FileIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl FileIndex {
    pub fn new() -> Self {
        Self::with_capacity(0)
    }

    pub fn with_capacity(cap: usize) -> Self {
        let mut rel_off = Vec::with_capacity(cap + 1);
        rel_off.push(0);
        let mut rel_lc_off = Vec::with_capacity(cap + 1);
        rel_lc_off.push(0);

        Self {
            roots_key: Vec::new(),
            roots_display: Vec::new(),
            root_to_id: FxHashMap::default(),
            exts: Vec::new(),
            ext_to_id: FxHashMap::default(),
            rel_buf: Vec::with_capacity(cap.saturating_mul(48)),
            rel_off,
            rel_lc_buf: Vec::with_capacity(cap.saturating_mul(48)),
            rel_lc_off,
            fname_start: Vec::with_capacity(cap),
            fname_lc_start: Vec::with_capacity(cap),
            sizes: Vec::with_capacity(cap),
            mtimes: Vec::with_capacity(cap),
            kinds: Vec::with_capacity(cap),
            root_ids: Vec::with_capacity(cap),
            ext_ids: Vec::with_capacity(cap),
            flags: Vec::with_capacity(cap),
            path_index: FxHashMap::with_capacity_and_hasher(cap, Default::default()),
            live_count: 0,
            dead_count: 0,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.live_count
    }

    pub fn is_empty(&self) -> bool {
        self.live_count == 0
    }

    /// Returns total allocated slots including tombstones.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn slot_count(&self) -> usize {
        self.flags.len()
    }

    /// Approximate heap memory footprint in bytes (useful for diagnostics and benchmarks).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn estimated_memory_bytes(&self) -> usize {
        let roots_bytes: usize = self
            .roots_key
            .iter()
            .chain(self.roots_display.iter())
            .map(|s| s.capacity() + std::mem::size_of::<String>())
            .sum();
        let exts_bytes: usize = self
            .exts
            .iter()
            .map(|s| s.capacity() + std::mem::size_of::<String>())
            .sum();
        let arrays_bytes = self.rel_buf.capacity()
            + self.rel_off.capacity() * std::mem::size_of::<u32>()
            + self.rel_lc_buf.capacity()
            + self.rel_lc_off.capacity() * std::mem::size_of::<u32>()
            + self.fname_start.capacity() * std::mem::size_of::<u16>()
            + self.fname_lc_start.capacity() * std::mem::size_of::<u16>()
            + self.sizes.capacity() * std::mem::size_of::<u64>()
            + self.mtimes.capacity() * std::mem::size_of::<i64>()
            + self.kinds.capacity()
            + self.root_ids.capacity() * std::mem::size_of::<u16>()
            + self.ext_ids.capacity() * std::mem::size_of::<u16>()
            + self.flags.capacity();
        // HashMap bucket table (~24 bytes per entry capacity)
        let hash_bytes = self.path_index.capacity() * 24;
        roots_bytes + exts_bytes + arrays_bytes + hash_bytes
    }

    fn intern_root(&mut self, root_key: &str, root_display: &str) -> u16 {
        if let Some(&id) = self.root_to_id.get(root_key) {
            return id;
        }
        let id = self.roots_key.len().min(u16::MAX as usize) as u16;
        self.roots_key.push(root_key.to_string());
        self.roots_display.push(root_display.to_string());
        self.root_to_id.insert(root_key.to_string(), id);
        id
    }

    fn intern_ext(&mut self, ext: &str) -> u16 {
        if let Some(&id) = self.ext_to_id.get(ext) {
            return id;
        }
        let id = self.exts.len().min(u16::MAX as usize) as u16;
        self.exts.push(ext.to_string());
        self.ext_to_id.insert(ext.to_string(), id);
        id
    }

    /// Inserts or replaces a single file record in O(1) amortized time.
    pub fn upsert(&mut self, rec: &FileIndexRecord) {
        let root_id = self.intern_root(&rec.root_key, &rec.root_display);
        let ext_id = self.intern_ext(&rec.ext);
        let path_hash = hash_str(&rec.path_key);

        // If an existing live entry matches the exact same normalized path key, tombstone or update it in place
        let rel_lc = rec.rel_path.to_lowercase();
        let existing_idx = self.find_live_slot(path_hash, root_id, &rel_lc);

        if let Some(idx) = existing_idx {
            // Fast path: if rel_path bytes didn't change (typical metadata/content modify), update in place!
            if self.rel_str(idx) == rec.rel_path {
                self.sizes[idx] = rec.size;
                self.mtimes[idx] = rec.mtime_secs;
                self.kinds[idx] = file_kind_to_u8(rec.kind);
                self.ext_ids[idx] = ext_id;
                let mut f = FLAG_ALIVE;
                if rec.is_scanned_pdf {
                    f |= FLAG_SCANNED_PDF;
                }
                if rec.has_content {
                    f |= FLAG_HAS_CONTENT;
                }
                self.flags[idx] = f;
                return;
            }
            // Path casing changed: tombstone old slot and append new slot
            self.tombstone_slot(idx, path_hash);
        }

        self.append_entry(
            path_hash,
            root_id,
            ext_id,
            &rec.rel_path,
            &rel_lc,
            rec.kind,
            rec.size,
            rec.mtime_secs,
            rec.is_scanned_pdf,
            rec.has_content,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn append_entry(
        &mut self,
        path_hash: u64,
        root_id: u16,
        ext_id: u16,
        rel_path: &str,
        rel_lc: &str,
        kind: FileKind,
        size: u64,
        mtime_secs: i64,
        is_scanned_pdf: bool,
        has_content: bool,
    ) {
        let idx = self.flags.len() as u32;

        self.rel_buf.extend_from_slice(rel_path.as_bytes());
        self.rel_off.push(self.rel_buf.len() as u32);

        self.rel_lc_buf.extend_from_slice(rel_lc.as_bytes());
        self.rel_lc_off.push(self.rel_lc_buf.len() as u32);

        let f_start = rel_path
            .rfind('/')
            .map_or(0, |pos| pos + 1)
            .min(u16::MAX as usize) as u16;
        let f_lc_start = rel_lc
            .rfind('/')
            .map_or(0, |pos| pos + 1)
            .min(u16::MAX as usize) as u16;
        self.fname_start.push(f_start);
        self.fname_lc_start.push(f_lc_start);

        self.sizes.push(size);
        self.mtimes.push(mtime_secs);
        self.kinds.push(file_kind_to_u8(kind));
        self.root_ids.push(root_id);
        self.ext_ids.push(ext_id);

        let mut f = FLAG_ALIVE;
        if is_scanned_pdf {
            f |= FLAG_SCANNED_PDF;
        }
        if has_content {
            f |= FLAG_HAS_CONTENT;
        }
        self.flags.push(f);

        self.path_index.entry(path_hash).or_default().push(idx);
        self.live_count += 1;
    }

    fn find_live_slot(&self, path_hash: u64, root_id: u16, rel_lc: &str) -> Option<usize> {
        let bucket = self.path_index.get(&path_hash)?;
        for &slot in bucket {
            let i = slot as usize;
            if (self.flags[i] & FLAG_ALIVE) != 0
                && self.root_ids[i] == root_id
                && self.rel_lc_str(i) == rel_lc
            {
                return Some(i);
            }
        }
        None
    }

    fn tombstone_slot(&mut self, idx: usize, path_hash: u64) {
        if (self.flags[idx] & FLAG_ALIVE) != 0 {
            self.flags[idx] &= !FLAG_ALIVE;
            self.live_count = self.live_count.saturating_sub(1);
            self.dead_count += 1;
        }
        if let Some(bucket) = self.path_index.get_mut(&path_hash) {
            bucket.retain(|s| *s as usize != idx);
            if bucket.is_empty() {
                self.path_index.remove(&path_hash);
            }
        }
    }

    /// Removes a file by normalized `path_key`. Returns `true` if a live entry was removed.
    pub fn remove_by_path_key(&mut self, path_key: &str) -> bool {
        let path_hash = hash_str(path_key);
        let Some(bucket) = self.path_index.get(&path_hash).cloned() else {
            return false;
        };
        let mut removed = false;
        for slot in bucket {
            let i = slot as usize;
            if (self.flags[i] & FLAG_ALIVE) == 0 {
                continue;
            }
            let full_key = self.reconstruct_path_key(i);
            if full_key == path_key {
                self.tombstone_slot(i, path_hash);
                removed = true;
            }
        }
        if removed {
            self.maybe_compact();
        }
        removed
    }

    /// Removes all files under a deleted/renamed directory (given its normalized `root_key` and
    /// lowercased `rel_dir_prefix`, e.g. `"sub/folder"`). Returns count of removed entries.
    pub fn remove_dir_prefix(&mut self, root_key: &str, rel_dir_prefix_lc: &str) -> usize {
        let Some(&target_root_id) = self.root_to_id.get(root_key) else {
            return 0;
        };
        let clean = rel_dir_prefix_lc.trim_matches('/');
        if clean.is_empty() {
            return self.remove_root_key(root_key);
        }
        let prefix_with_slash = format!("{clean}/");
        let mut removed = 0usize;
        for i in 0..self.flags.len() {
            if (self.flags[i] & FLAG_ALIVE) == 0 || self.root_ids[i] != target_root_id {
                continue;
            }
            let rel_lc = self.rel_lc_str(i);
            if rel_lc == clean || rel_lc.starts_with(&prefix_with_slash) {
                let full_key = self.reconstruct_path_key(i);
                let h = hash_str(&full_key);
                self.tombstone_slot(i, h);
                removed += 1;
            }
        }
        if removed > 0 {
            self.maybe_compact();
        }
        removed
    }

    /// Removes all entries belonging to `root_key`.
    pub fn remove_root_key(&mut self, root_key: &str) -> usize {
        let Some(&target_root_id) = self.root_to_id.get(root_key) else {
            return 0;
        };
        let mut removed = 0usize;
        for i in 0..self.flags.len() {
            if (self.flags[i] & FLAG_ALIVE) != 0 && self.root_ids[i] == target_root_id {
                let full_key = self.reconstruct_path_key(i);
                let h = hash_str(&full_key);
                self.tombstone_slot(i, h);
                removed += 1;
            }
        }
        if removed > 0 {
            self.maybe_compact();
        }
        removed
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }

    /// Compacts tombstoned slots when dead ratio exceeds threshold so buffers never grow unbounded.
    pub fn maybe_compact(&mut self) {
        if self.dead_count < 2_048 || self.dead_count * 4 < self.flags.len() {
            return;
        }
        self.compact();
    }

    pub fn compact(&mut self) {
        if self.dead_count == 0 {
            return;
        }
        let mut fresh = Self::with_capacity(self.live_count);
        for i in 0..self.flags.len() {
            if (self.flags[i] & FLAG_ALIVE) == 0 {
                continue;
            }
            let r_id = self.root_ids[i] as usize;
            let e_id = self.ext_ids[i] as usize;
            let new_root = fresh.intern_root(&self.roots_key[r_id], &self.roots_display[r_id]);
            let new_ext = fresh.intern_ext(&self.exts[e_id]);
            let rel = self.rel_str(i).to_string();
            let rel_lc = self.rel_lc_str(i).to_string();
            let full_key = self.reconstruct_path_key(i);
            let h = hash_str(&full_key);
            let f = self.flags[i];
            fresh.append_entry(
                h,
                new_root,
                new_ext,
                &rel,
                &rel_lc,
                u8_to_file_kind(self.kinds[i]),
                self.sizes[i],
                self.mtimes[i],
                (f & FLAG_SCANNED_PDF) != 0,
                (f & FLAG_HAS_CONTENT) != 0,
            );
        }
        *self = fresh;
    }

    #[inline]
    fn rel_bytes(&self, i: usize) -> &[u8] {
        let s = self.rel_off[i] as usize;
        let e = self.rel_off[i + 1] as usize;
        &self.rel_buf[s..e]
    }

    #[inline]
    fn rel_str(&self, i: usize) -> &str {
        // SAFETY: `rel_buf` is exclusively populated from valid `&str` UTF-8 bytes at valid offsets.
        unsafe { std::str::from_utf8_unchecked(self.rel_bytes(i)) }
    }

    #[inline]
    fn rel_lc_bytes(&self, i: usize) -> &[u8] {
        let s = self.rel_lc_off[i] as usize;
        let e = self.rel_lc_off[i + 1] as usize;
        &self.rel_lc_buf[s..e]
    }

    #[inline]
    fn rel_lc_str(&self, i: usize) -> &str {
        // SAFETY: `rel_lc_buf` is exclusively populated from valid `&str` UTF-8 bytes at valid offsets.
        unsafe { std::str::from_utf8_unchecked(self.rel_lc_bytes(i)) }
    }

    #[inline]
    fn fname_str(&self, i: usize) -> &str {
        let rel = self.rel_str(i);
        let start = self.fname_start[i] as usize;
        if start < u16::MAX as usize && start <= rel.len() {
            &rel[start..]
        } else {
            rel.rsplit('/').next().unwrap_or(rel)
        }
    }

    #[inline]
    fn fname_bytes(&self, i: usize) -> &[u8] {
        self.fname_str(i).as_bytes()
    }

    #[inline]
    fn fname_lc_bytes(&self, i: usize) -> &[u8] {
        let rel = self.rel_lc_bytes(i);
        let start = self.fname_lc_start[i] as usize;
        if start < u16::MAX as usize && start <= rel.len() {
            &rel[start..]
        } else {
            match memchr::memrchr(b'/', rel) {
                Some(pos) => &rel[pos + 1..],
                None => rel,
            }
        }
    }

    fn reconstruct_display_path(&self, i: usize) -> PathBuf {
        let root_display = &self.roots_display[self.root_ids[i] as usize];
        let rel = self.rel_str(i);
        join_root_and_rel(root_display, rel)
    }

    fn reconstruct_path_key(&self, i: usize) -> String {
        let display = self.reconstruct_display_path(i);
        normalize_path_key(&display)
    }

    /// Searches the in-memory SoA index with zero disk I/O.
    /// Supports all query features: AND terms, `-exclude`, `ext:`, `kind`, `root`, `date`, `size`,
    /// and Regex mode. Evaluates all matching entries (no early `WalkState::Quit` drop) and
    /// materializes `SearchHit` only for the top `max_results`.
    pub fn search(
        &self,
        roots: &[PathBuf],
        query: &SearchQuery,
        cancel: &AtomicBool,
        max_results: usize,
    ) -> Vec<SearchHit> {
        if self.live_count == 0 || roots.is_empty() || max_results == 0 {
            return Vec::new();
        }
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }

        // Resolve allowed root_ids
        let mut allowed_roots: SmallVec<[u16; 8]> = SmallVec::new();
        for r in roots {
            let rk = normalize_path_key(r);
            if let Some(&id) = self.root_to_id.get(&rk)
                && !allowed_roots.contains(&id)
            {
                allowed_roots.push(id);
            }
        }
        if allowed_roots.is_empty() {
            return Vec::new();
        }
        let all_roots_allowed = allowed_roots.len() == self.roots_key.len();

        // Resolve allowed ext_ids
        let mut allowed_exts: SmallVec<[u16; 8]> = SmallVec::new();
        let has_ext_filter = !query.extensions.is_empty();
        if has_ext_filter {
            for ext in &query.extensions {
                if let Some(&id) = self.ext_to_id.get(ext.as_str())
                    && !allowed_exts.contains(&id)
                {
                    allowed_exts.push(id);
                }
            }
            if allowed_exts.is_empty() {
                return Vec::new();
            }
        }

        let kind_filter = if query.kind == FileKind::All {
            None
        } else {
            Some(file_kind_to_u8(query.kind))
        };

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let (mtime_min, mtime_max) = query.resolved_mtime_bounds(now_secs);
        let (size_min, size_max) = query.resolved_size_bounds();
        if let (Some(lo), Some(hi)) = (size_min, size_max)
            && lo > hi
        {
            return Vec::new();
        }
        if let (Some(lo), Some(hi)) = (mtime_min, mtime_max)
            && lo > hi
        {
            return Vec::new();
        }

        // Build SIMD memmem finders once for the query
        let inc_group_finders: Vec<Vec<Finder<'_>>> = query
            .include_groups
            .iter()
            .map(|group| group.iter().map(|t| Finder::new(t.as_bytes())).collect())
            .collect();
        let excl_finders: Vec<Finder<'_>> = query
            .exclude_terms
            .iter()
            .map(|t| Finder::new(t.as_bytes()))
            .collect();
        let path_finders: Vec<Finder<'_>> = query
            .path_filters
            .iter()
            .map(|p| Finder::new(p.as_bytes()))
            .collect();
        let first_inc_bytes = query
            .include_groups
            .first()
            .and_then(|g| g.first())
            .map(|s| s.as_bytes());

        let ctx = ScanCtx {
            allowed_roots: &allowed_roots,
            all_roots_allowed,
            allowed_exts: &allowed_exts,
            has_ext_filter,
            kind_filter,
            mtime_min,
            mtime_max,
            size_min,
            size_max,
            case_sensitive: query.case_sensitive,
            regex: query.regex.as_ref(),
            inc_group_finders: &inc_group_finders,
            excl_finders: &excl_finders,
            path_finders: &path_finders,
            first_inc_bytes,
            has_text_criteria: query.has_text_criteria(),
        };

        let total_slots = self.flags.len();
        let mut candidates: Vec<ScoredSlot> = if total_slots >= PARALLEL_THRESHOLD {
            let num_chunks = total_slots.div_ceil(SCAN_CHUNK_SIZE);
            (0..num_chunks)
                .into_par_iter()
                .map(|chunk_idx| {
                    if cancel.load(Ordering::Relaxed) {
                        return Vec::new();
                    }
                    let start = chunk_idx * SCAN_CHUNK_SIZE;
                    let end = (start + SCAN_CHUNK_SIZE).min(total_slots);
                    let mut local = Vec::new();
                    self.scan_range(start, end, &ctx, &mut local);
                    local
                })
                .reduce(Vec::new, |mut acc, mut part| {
                    acc.append(&mut part);
                    acc
                })
        } else {
            let mut local = Vec::new();
            self.scan_range(0, total_slots, &ctx, &mut local);
            local
        };

        if cancel.load(Ordering::Relaxed) || candidates.is_empty() {
            return Vec::new();
        }

        // O(N) top-K selection before sorting and materializing SearchHit
        let cmp_slot = |a: &ScoredSlot, b: &ScoredSlot| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.mtime.cmp(&a.mtime))
                .then_with(|| {
                    self.fname_str(a.idx as usize)
                        .cmp(self.fname_str(b.idx as usize))
                })
        };

        if candidates.len() > max_results {
            candidates.select_nth_unstable_by(max_results, cmp_slot);
            candidates.truncate(max_results);
        }
        candidates.sort_unstable_by(cmp_slot);

        candidates
            .into_iter()
            .map(|c| {
                let i = c.idx as usize;
                let path = self.reconstruct_display_path(i);
                let rel_path = self.rel_str(i).to_string();
                let filename = self.fname_str(i).to_string();
                let kind = u8_to_file_kind(self.kinds[i]);
                let is_scanned_pdf = (self.flags[i] & FLAG_SCANNED_PDF) != 0;
                SearchHit::new(
                    path,
                    rel_path,
                    filename,
                    kind,
                    self.sizes[i],
                    self.mtimes[i],
                    HitSource::Filename,
                    None,
                    is_scanned_pdf,
                    c.score,
                )
            })
            .collect()
    }

    #[inline]
    fn scan_range(&self, start: usize, end: usize, ctx: &ScanCtx<'_>, out: &mut Vec<ScoredSlot>) {
        let flags = &self.flags;
        let root_ids = &self.root_ids;
        let kinds = &self.kinds;
        let ext_ids = &self.ext_ids;
        let sizes = &self.sizes;
        let mtimes = &self.mtimes;

        for i in start..end {
            // 1. Fixed-width metadata pre-filters (cheapest first, zero string reads on reject)
            if (flags[i] & FLAG_ALIVE) == 0 {
                continue;
            }
            if !ctx.all_roots_allowed && !ctx.allowed_roots.contains(&root_ids[i]) {
                continue;
            }
            if let Some(kf) = ctx.kind_filter
                && kinds[i] != kf
            {
                continue;
            }
            if ctx.has_ext_filter && !ctx.allowed_exts.contains(&ext_ids[i]) {
                continue;
            }
            if let Some(min_t) = ctx.mtime_min
                && mtimes[i] < min_t
            {
                continue;
            }
            if let Some(max_t) = ctx.mtime_max
                && mtimes[i] > max_t
            {
                continue;
            }
            if let Some(min_s) = ctx.size_min
                && sizes[i] < min_s
            {
                continue;
            }
            if let Some(max_s) = ctx.size_max
                && sizes[i] > max_s
            {
                continue;
            }
            if !ctx.path_finders.is_empty() {
                let rel_lc = self.rel_lc_bytes(i);
                if !ctx.path_finders.iter().all(|f| f.find(rel_lc).is_some()) {
                    continue;
                }
            }

            // 2. Text matching (SIMD memmem or precompiled Regex)
            let score = if let Some(re) = ctx.regex {
                let rel_orig = self.rel_str(i);
                if !re.is_match(rel_orig) {
                    continue;
                }
                if re.is_match(self.fname_str(i)) {
                    90
                } else {
                    75
                }
            } else if ctx.has_text_criteria {
                let rel_hay = if ctx.case_sensitive {
                    self.rel_bytes(i)
                } else {
                    self.rel_lc_bytes(i)
                };

                // Fast path for single AND group vs OR-of-AND groups
                let matched_group_idx = if ctx.inc_group_finders.len() == 1 {
                    let group = &ctx.inc_group_finders[0];
                    if group.iter().all(|f| f.find(rel_hay).is_some()) {
                        Some(0usize)
                    } else {
                        None
                    }
                } else {
                    ctx.inc_group_finders
                        .iter()
                        .position(|group| !group.is_empty() && group.iter().all(|f| f.find(rel_hay).is_some()))
                };

                let Some(g_idx) = matched_group_idx else {
                    continue;
                };
                let mut excluded = false;
                for finder in ctx.excl_finders {
                    if finder.find(rel_hay).is_some() {
                        excluded = true;
                        break;
                    }
                }
                if excluded {
                    continue;
                }

                // Rank filename matches above directory-only matches
                let fname_hay = if ctx.case_sensitive {
                    self.fname_bytes(i)
                } else {
                    self.fname_lc_bytes(i)
                };
                let matched_group = &ctx.inc_group_finders[g_idx];
                let mut s = if g_idx == 0
                    && let Some(first) = ctx.first_inc_bytes
                {
                    if fname_hay == first {
                        120
                    } else if fname_hay.starts_with(first) {
                        100
                    } else if matched_group[0].find(fname_hay).is_some() {
                        85
                    } else {
                        70
                    }
                } else if matched_group.iter().any(|f| f.find(fname_hay).is_some()) {
                    85
                } else {
                    70
                };
                if matched_group.len() > 1
                    && s >= 85
                    && matched_group[1..]
                        .iter()
                        .all(|f| f.find(fname_hay).is_some())
                {
                    s += 5;
                }
                s
            } else {
                // Empty query: still honor `-exclude` terms
                if !ctx.excl_finders.is_empty() {
                    let rel_hay = if ctx.case_sensitive {
                        self.rel_bytes(i)
                    } else {
                        self.rel_lc_bytes(i)
                    };
                    if ctx.excl_finders.iter().any(|f| f.find(rel_hay).is_some()) {
                        continue;
                    }
                }
                40
            };

            out.push(ScoredSlot {
                score,
                mtime: mtimes[i],
                idx: i as u32,
            });
        }
    }
}

#[derive(Clone, Copy)]
struct ScoredSlot {
    score: i32,
    mtime: i64,
    idx: u32,
}

struct ScanCtx<'a> {
    allowed_roots: &'a [u16],
    all_roots_allowed: bool,
    allowed_exts: &'a [u16],
    has_ext_filter: bool,
    kind_filter: Option<u8>,
    mtime_min: Option<i64>,
    mtime_max: Option<i64>,
    size_min: Option<u64>,
    size_max: Option<u64>,
    case_sensitive: bool,
    regex: Option<&'a regex::Regex>,
    inc_group_finders: &'a [Vec<Finder<'a>>],
    excl_finders: &'a [Finder<'a>],
    path_finders: &'a [Finder<'a>],
    first_inc_bytes: Option<&'a [u8]>,
    has_text_criteria: bool,
}

#[inline]
fn hash_str(s: &str) -> u64 {
    let mut h = FxHasher::default();
    s.hash(&mut h);
    h.finish()
}

#[inline]
pub fn file_kind_to_u8(kind: FileKind) -> u8 {
    match kind {
        FileKind::All => 0,
        FileKind::Pdf => 1,
        FileKind::Office => 2,
        FileKind::Code => 3,
        FileKind::Text => 4,
        FileKind::Image => 5,
        FileKind::Other => 6,
    }
}

#[inline]
pub fn u8_to_file_kind(v: u8) -> FileKind {
    match v {
        0 => FileKind::All,
        1 => FileKind::Pdf,
        2 => FileKind::Office,
        3 => FileKind::Code,
        4 => FileKind::Text,
        5 => FileKind::Image,
        _ => FileKind::Other,
    }
}

/// Derives the original-cased `root_display` path from a file's `display_path` and `rel_path`.
pub fn derive_root_display(root_key: &str, display_path: &str, rel_path: &str) -> String {
    if rel_path.is_empty() || Path::new(rel_path).is_absolute() {
        return root_key.to_string();
    }
    let rel_native = rel_path.replace('/', "\\");
    if display_path.len() > rel_native.len() {
        let split_at = display_path.len() - rel_native.len();
        if display_path.is_char_boundary(split_at) {
            let tail = &display_path[split_at..];
            if tail.eq_ignore_ascii_case(&rel_native) {
                let prefix = &display_path[..split_at];
                // Preserve trailing backslash for drive roots like `C:\`
                let trimmed = if prefix.len() == 3
                    && prefix.as_bytes()[1] == b':'
                    && (prefix.ends_with('\\') || prefix.ends_with('/'))
                {
                    prefix
                } else {
                    prefix.trim_end_matches(['\\', '/'])
                };
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
    }
    root_key.to_string()
}

pub fn join_root_and_rel(root_display: &str, rel_path: &str) -> PathBuf {
    if Path::new(rel_path).is_absolute() {
        return PathBuf::from(rel_path);
    }
    let mut s = String::with_capacity(root_display.len() + 1 + rel_path.len());
    s.push_str(root_display);
    if !s.ends_with('\\') && !s.ends_with('/') {
        s.push(std::path::MAIN_SEPARATOR);
    }
    #[cfg(target_os = "windows")]
    {
        for (idx, part) in rel_path.split('/').enumerate() {
            if idx > 0 {
                s.push('\\');
            }
            s.push_str(part);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        s.push_str(rel_path);
    }
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::search::parse_query;
    use crate::core::types::{DateFilter, SearchScope, SizeFilter};
    use std::time::Instant;

    #[test]
    fn soa_file_index_supports_filters_regex_updates_deletes_and_compaction() {
        let mut idx = FileIndex::with_capacity(16);
        let root_a = PathBuf::from(r"C:\ProjA");
        let root_b = PathBuf::from(r"C:\ProjB");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let make_rec = |root: &Path, rel: &str, size: u64, mtime: i64| {
            let full = join_root_and_rel(&root.to_string_lossy(), rel);
            let ext = full
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            FileIndexRecord {
                root_key: normalize_path_key(root),
                root_display: root.to_string_lossy().to_string(),
                path_key: normalize_path_key(&full),
                rel_path: rel.to_string(),
                kind: FileKind::from_path(&full),
                ext,
                size,
                mtime_secs: mtime,
                is_scanned_pdf: false,
                has_content: true,
            }
        };

        idx.upsert(&make_rec(&root_a, "docs/電源回路_Rev3.pdf", 500_000, now));
        idx.upsert(&make_rec(
            &root_a,
            "docs/電源回路_old.pdf",
            2_500_000,
            now - 10 * 86_400,
        ));
        idx.upsert(&make_rec(&root_a, "src/power_ctrl.rs", 4_000, now));
        idx.upsert(&make_rec(&root_b, "notes/電源メモ.md", 1_200, now));

        assert_eq!(idx.len(), 4);
        let cancel = AtomicBool::new(false);

        // AND + exclude + ext filter
        let q = parse_query(
            "電源 -old ext:pdf",
            false,
            SearchScope::Filename,
            FileKind::Pdf,
            DateFilter::Last7Days,
            SizeFilter::Under1Mb,
            "",
        )
        .unwrap();
        let hits = idx.search(&[root_a.clone(), root_b.clone()], &q, &cancel, 50);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "電源回路_Rev3.pdf");
        assert_eq!(hits[0].path, PathBuf::from(r"C:\ProjA\docs\電源回路_Rev3.pdf"));

        // Regex mode
        let q_re = parse_query(
            r"rev\d+\.pdf$",
            true,
            SearchScope::Filename,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_re = idx.search(std::slice::from_ref(&root_a), &q_re, &cancel, 50);
        assert_eq!(hits_re.len(), 1);
        assert_eq!(hits_re[0].filename, "電源回路_Rev3.pdf");

        // Root isolation
        let q_all = parse_query(
            "電源",
            false,
            SearchScope::Filename,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_b = idx.search(std::slice::from_ref(&root_b), &q_all, &cancel, 50);
        assert_eq!(hits_b.len(), 1);
        assert_eq!(hits_b[0].filename, "電源メモ.md");

        // In-place update
        idx.upsert(&make_rec(&root_a, "src/power_ctrl.rs", 9_999, now + 10));
        assert_eq!(idx.len(), 4);

        // Single delete + dir prefix delete + compaction
        let removed_one = idx.remove_by_path_key(&normalize_path_key(Path::new(
            r"C:\ProjA\src\power_ctrl.rs",
        )));
        assert!(removed_one);
        assert_eq!(idx.len(), 3);

        let removed_dir = idx.remove_dir_prefix(&normalize_path_key(&root_a), "docs");
        assert_eq!(removed_dir, 2);
        assert_eq!(idx.len(), 1);

        idx.compact();
        assert_eq!(idx.len(), 1);
        assert_eq!(idx.slot_count(), 1);
    }

    #[test]
    fn extended_syntax_or_path_size_modified_and_case_sensitive_on_file_index() {
        use crate::core::search::parse_query_with_options;

        let mut idx = FileIndex::with_capacity(8);
        let root = PathBuf::from(r"C:\Work");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let make_rec = |rel: &str, size: u64, mtime: i64| {
            let full = join_root_and_rel(&root.to_string_lossy(), rel);
            let ext = full
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            FileIndexRecord {
                root_key: normalize_path_key(&root),
                root_display: root.to_string_lossy().to_string(),
                path_key: normalize_path_key(&full),
                rel_path: rel.to_string(),
                kind: FileKind::from_path(&full),
                ext,
                size,
                mtime_secs: mtime,
                is_scanned_pdf: false,
                has_content: true,
            }
        };

        idx.upsert(&make_rec("hw/rev4/PowerSpec.pdf", 12 * 1024 * 1024, now - 3600));
        idx.upsert(&make_rec("hw/rev3/power_old.pdf", 200 * 1024, now - 20 * 86_400));
        idx.upsert(&make_rec("sw/ThermalCtrl.rs", 150 * 1024, now - 2 * 86_400));

        let cancel = AtomicBool::new(false);

        // OR query
        let q_or = parse_query(
            "powerspec | thermalctrl",
            false,
            SearchScope::Filename,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_or = idx.search(std::slice::from_ref(&root), &q_or, &cancel, 20);
        assert_eq!(hits_or.len(), 2);

        // path: + size:>10mb + modified:7d
        let q_meta = parse_query(
            "path:hw/rev4 size:>10mb modified:7d",
            false,
            SearchScope::Filename,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_meta = idx.search(std::slice::from_ref(&root), &q_meta, &cancel, 20);
        assert_eq!(hits_meta.len(), 1);
        assert_eq!(hits_meta[0].filename, "PowerSpec.pdf");

        // size:<500kb + dir:sw
        let q_small = parse_query(
            "dir:sw size:<500kb",
            false,
            SearchScope::Filename,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_small = idx.search(std::slice::from_ref(&root), &q_small, &cancel, 20);
        assert_eq!(hits_small.len(), 1);
        assert_eq!(hits_small[0].filename, "ThermalCtrl.rs");

        // Case-sensitive (Aa)
        let q_cs = parse_query_with_options(
            "Power",
            false,
            true,
            SearchScope::Filename,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let hits_cs = idx.search(std::slice::from_ref(&root), &q_cs, &cancel, 20);
        assert_eq!(hits_cs.len(), 1);
        assert_eq!(hits_cs[0].filename, "PowerSpec.pdf");
    }

    #[test]
    fn benchmark_100k_soa_filename_index_under_2ms() {
        const N: usize = 100_000;
        let root = PathBuf::from(r"C:\BenchWorkspace");
        let root_key = normalize_path_key(&root);
        let root_display = root.to_string_lossy().to_string();
        let now = 1_750_000_000i64;

        let mut idx = FileIndex::with_capacity(N);
        let exts = ["rs", "md", "pdf", "docx", "xlsx", "txt", "png", "kicad_pcb"];
        let kinds = [
            FileKind::Code,
            FileKind::Text,
            FileKind::Pdf,
            FileKind::Office,
            FileKind::Office,
            FileKind::Text,
            FileKind::Image,
            FileKind::Code,
        ];

        for i in 0..N {
            let ext_i = i % exts.len();
            let rel = if i == 99_950 {
                "hardware/rev4/電源回路_最終設計書_Rev4.pdf".to_string()
            } else if i == 42_123 {
                "hardware/rev3/電源回路_旧版.pdf".to_string()
            } else {
                format!(
                    "projects/proj_{:03}/module_{:02}/artifact_{:06}.{}",
                    i % 200,
                    i % 50,
                    i,
                    exts[ext_i]
                )
            };
            let full = join_root_and_rel(&root_display, &rel);
            let is_target_pdf = i == 99_950 || i == 42_123;
            idx.upsert(&FileIndexRecord {
                root_key: root_key.clone(),
                root_display: root_display.clone(),
                path_key: normalize_path_key(&full),
                rel_path: rel,
                ext: if is_target_pdf {
                    "pdf".to_string()
                } else {
                    exts[ext_i].to_string()
                },
                kind: if is_target_pdf {
                    FileKind::Pdf
                } else {
                    kinds[ext_i]
                },
                size: ((i % 4096) as u64 + 1) * 512,
                mtime_secs: now - (i as i64),
                is_scanned_pdf: false,
                has_content: true,
            });
        }

        assert_eq!(idx.len(), N);
        let mem_mb = idx.estimated_memory_bytes() as f64 / (1024.0 * 1024.0);
        eprintln!("[BENCH B1] 100k FileIndex memory = {mem_mb:.2} MB");

        // 1. Unfiltered full 100k scan (`FileKind::All`, scans all 100k lowercase paths via SIMD memmem + rayon)
        let q_unfiltered = parse_query(
            "電源回路 -旧版",
            false,
            SearchScope::Filename,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let cancel = AtomicBool::new(false);

        let _ = idx.search(std::slice::from_ref(&root), &q_unfiltered, &cancel, 400);
        let runs = 10;
        let t0 = Instant::now();
        let mut last_hits = Vec::new();
        for _ in 0..runs {
            last_hits = idx.search(std::slice::from_ref(&root), &q_unfiltered, &cancel, 400);
        }
        let unfiltered_ms = t0.elapsed().as_secs_f64() * 1000.0 / runs as f64;
        assert_eq!(last_hits.len(), 1);
        assert_eq!(last_hits[0].filename, "電源回路_最終設計書_Rev4.pdf");

        // 2. Filtered scan (`ext:pdf` + `FileKind::Pdf`)
        let q_filtered = parse_query(
            "電源回路 -旧版 ext:pdf",
            false,
            SearchScope::Filename,
            FileKind::Pdf,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let _ = idx.search(std::slice::from_ref(&root), &q_filtered, &cancel, 400);
        let t1 = Instant::now();
        let mut filtered_hits = Vec::new();
        for _ in 0..runs {
            filtered_hits = idx.search(std::slice::from_ref(&root), &q_filtered, &cancel, 400);
        }
        let filtered_ms = t1.elapsed().as_secs_f64() * 1000.0 / runs as f64;
        assert_eq!(filtered_hits.len(), 1);

        eprintln!(
            "[BENCH B1] 100k filename search avg: unfiltered={unfiltered_ms:.3} ms, ext+kind filtered={filtered_ms:.3} ms (mem={mem_mb:.2} MB)"
        );

        // Strict < 2ms assertion in release mode (debug builds are ~10-20x slower)
        #[cfg(not(debug_assertions))]
        {
            assert!(
                unfiltered_ms < 2.0,
                "100k unfiltered filename search took {unfiltered_ms:.3} ms, expected < 2.0 ms"
            );
            assert!(
                filtered_ms < 2.0,
                "100k filtered filename search took {filtered_ms:.3} ms, expected < 2.0 ms"
            );
        }
    }
}
