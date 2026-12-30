use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rayon::prelude::*;
use roaring::RoaringBitmap;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::core::file_index::file_kind_to_u8;
use crate::core::search::SearchQuery;
use crate::core::types::{FileKind, normalize_path_key};

/// Input metadata for registering a document in `BigramIndex`.
#[derive(Debug, Clone)]
pub struct BigramDocMeta {
    pub path_key: String,
    pub root_key: String,
    pub ext: String,
    pub kind: FileKind,
    pub size: u64,
    pub mtime_secs: i64,
}

#[derive(Debug, Clone, Copy)]
struct CompactDocMeta {
    root_id: u16,
    ext_id: u16,
    kind: u8,
    size: u64,
    mtime_secs: i64,
}

/// Pre-extracted token sets for a single document (enables parallel token extraction via rayon).
pub struct ExtractedTokens {
    pub doc_id: u32,
    pub meta: BigramDocMeta,
    pub unigrams: Vec<u32>,
    pub bigrams: Vec<u64>,
}

/// Result of Stage-1 RoaringBitmap candidate filtering.
pub struct CandidateResult {
    /// Candidate `doc_content.id` values ordered by `mtime_secs DESC`.
    pub doc_ids: Vec<u32>,
    /// Total matched candidates prior to any caller cap.
    pub total_candidates: usize,
}

/// In-memory Japanese 1–2 char + Bigram/Unigram inverted index backed by `RoaringBitmap`.
///
/// Does NOT duplicate document bodies in RAM. Instead, Stage-1 bitmap AND/NOT + metadata
/// filtering narrows 10,000+ documents down to exact candidate `doc_id`s in < 1 ms, and
/// Stage-2 fetches only those few `doc_id`s from SQLite `doc_content` by primary key.
#[derive(Clone)]
pub struct BigramIndex {
    /// 2-gram `((c1 as u64) << 32) | (c2 as u64)` -> `doc_id` bitmap.
    bigrams: FxHashMap<u64, RoaringBitmap>,
    /// 1-gram `c as u32` -> `doc_id` bitmap (powers 1-char queries like 「熱」「電源 a」).
    unigrams: FxHashMap<u32, RoaringBitmap>,

    /// Set of currently active `doc_id`s (O(1) tombstoning on update/delete).
    live_docs: RoaringBitmap,
    /// Per-root active `doc_id` bitmaps for instant root filtering.
    root_bitmaps: FxHashMap<u16, RoaringBitmap>,
    /// Per-`FileKind` active `doc_id` bitmaps (indexed by `file_kind_to_u8`).
    kind_bitmaps: [RoaringBitmap; 7],

    root_to_id: FxHashMap<String, u16>,
    ext_to_id: FxHashMap<String, u16>,
    next_root_id: u16,
    next_ext_id: u16,

    /// Compact per-doc metadata (24 bytes/doc) for Stage-1 ext/size/date filtering & mtime sort.
    doc_meta: FxHashMap<u32, CompactDocMeta>,
    /// Normalized path key -> current live `doc_id` for O(1) differential updates/removals.
    path_to_doc_id: FxHashMap<String, u32>,

    dead_since_prune: usize,
}

impl Default for BigramIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl BigramIndex {
    pub fn new() -> Self {
        Self {
            bigrams: FxHashMap::default(),
            unigrams: FxHashMap::default(),
            live_docs: RoaringBitmap::new(),
            root_bitmaps: FxHashMap::default(),
            kind_bitmaps: std::array::from_fn(|_| RoaringBitmap::new()),
            root_to_id: FxHashMap::default(),
            ext_to_id: FxHashMap::default(),
            next_root_id: 0,
            next_ext_id: 0,
            doc_meta: FxHashMap::default(),
            path_to_doc_id: FxHashMap::default(),
            dead_since_prune: 0,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn doc_count(&self) -> usize {
        self.live_docs.len() as usize
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.live_docs.is_empty()
    }

    /// Approximate in-memory footprint in bytes (roaring serialized sizes + metadata tables).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn estimated_memory_bytes(&self) -> usize {
        let bigram_bytes: usize = self
            .bigrams
            .values()
            .map(|bm| bm.serialized_size() + 32)
            .sum();
        let unigram_bytes: usize = self
            .unigrams
            .values()
            .map(|bm| bm.serialized_size() + 24)
            .sum();
        let meta_bytes = self.doc_meta.capacity() * (std::mem::size_of::<CompactDocMeta>() + 8)
            + self.path_to_doc_id.capacity() * 64;
        bigram_bytes + unigram_bytes + meta_bytes + self.live_docs.serialized_size()
    }

    fn intern_root(&mut self, root_key: &str) -> u16 {
        if let Some(&id) = self.root_to_id.get(root_key) {
            return id;
        }
        let id = self.next_root_id;
        self.next_root_id = self.next_root_id.saturating_add(1);
        self.root_to_id.insert(root_key.to_string(), id);
        id
    }

    fn intern_ext(&mut self, ext: &str) -> u16 {
        if let Some(&id) = self.ext_to_id.get(ext) {
            return id;
        }
        let id = self.next_ext_id;
        self.next_ext_id = self.next_ext_id.saturating_add(1);
        self.ext_to_id.insert(ext.to_string(), id);
        id
    }

    /// Extracts deduplicated normalized unigrams and bigrams from `content`.
    /// Safe to execute in parallel across threads before merging into `BigramIndex`.
    pub fn extract_tokens(doc_id: u32, meta: BigramDocMeta, content: &str) -> ExtractedTokens {
        let mut uni_set: FxHashSet<u32> = FxHashSet::default();
        let mut bi_set: FxHashSet<u64> = FxHashSet::default();

        let mut prev: Option<char> = None;
        for_each_normalized_char(content, |c| {
            if c.is_whitespace() || c.is_control() {
                prev = None;
                return;
            }
            uni_set.insert(c as u32);
            if let Some(p) = prev {
                bi_set.insert(pack_bigram(p, c));
            }
            prev = Some(c);
        });

        ExtractedTokens {
            doc_id,
            meta,
            unigrams: uni_set.into_iter().collect(),
            bigrams: bi_set.into_iter().collect(),
        }
    }

    /// Extracts tokens for a batch of documents in parallel via `rayon` and inserts them.
    pub fn insert_batch_parallel(&mut self, docs: Vec<(u32, BigramDocMeta, String)>) {
        if docs.is_empty() {
            return;
        }
        let extracted: Vec<ExtractedTokens> = docs
            .into_par_iter()
            .map(|(doc_id, meta, content)| Self::extract_tokens(doc_id, meta, &content))
            .collect();
        for tok in extracted {
            self.insert_extracted(tok);
        }
    }

    /// Inserts or updates a single document in the inverted index.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn upsert_document(&mut self, doc_id: u32, meta: BigramDocMeta, content: &str) {
        let tokens = Self::extract_tokens(doc_id, meta, content);
        self.insert_extracted(tokens);
    }

    /// Merges pre-extracted tokens into the bitmaps.
    pub fn insert_extracted(&mut self, tok: ExtractedTokens) {
        // Retire any previous doc_id for the same path_key (O(1) tombstone)
        if let Some(old_id) = self.path_to_doc_id.remove(&tok.meta.path_key) {
            if old_id == tok.doc_id {
                // Defensive: if caller reused same doc_id, force prune of old postings
                self.remove_doc_id_full(old_id);
            } else {
                self.retire_doc_id(old_id);
            }
        }

        let root_id = self.intern_root(&tok.meta.root_key);
        let ext_id = self.intern_ext(&tok.meta.ext);
        let kind_u8 = file_kind_to_u8(tok.meta.kind);

        self.live_docs.insert(tok.doc_id);
        self.root_bitmaps
            .entry(root_id)
            .or_default()
            .insert(tok.doc_id);
        if let Some(kb) = self.kind_bitmaps.get_mut(kind_u8 as usize) {
            kb.insert(tok.doc_id);
        }
        self.doc_meta.insert(
            tok.doc_id,
            CompactDocMeta {
                root_id,
                ext_id,
                kind: kind_u8,
                size: tok.meta.size,
                mtime_secs: tok.meta.mtime_secs,
            },
        );
        self.path_to_doc_id.insert(tok.meta.path_key, tok.doc_id);

        for u in tok.unigrams {
            self.unigrams.entry(u).or_default().insert(tok.doc_id);
        }
        for bg in tok.bigrams {
            self.bigrams.entry(bg).or_default().insert(tok.doc_id);
        }

        self.maybe_prune_dead();
    }

    /// Updates only metadata (size/mtime/kind/ext) if a file's content did not change.
    #[allow(dead_code)]
    pub fn update_metadata_only(&mut self, meta: &BigramDocMeta) {
        let Some(&doc_id) = self.path_to_doc_id.get(&meta.path_key) else {
            return;
        };
        let new_root = self.intern_root(&meta.root_key);
        let new_ext = self.intern_ext(&meta.ext);
        let new_kind = file_kind_to_u8(meta.kind);

        if let Some(existing) = self.doc_meta.get_mut(&doc_id) {
            if existing.root_id != new_root {
                if let Some(bm) = self.root_bitmaps.get_mut(&existing.root_id) {
                    bm.remove(doc_id);
                }
                self.root_bitmaps
                    .entry(new_root)
                    .or_default()
                    .insert(doc_id);
                existing.root_id = new_root;
            }
            if existing.kind != new_kind {
                if let Some(kb) = self.kind_bitmaps.get_mut(existing.kind as usize) {
                    kb.remove(doc_id);
                }
                if let Some(kb) = self.kind_bitmaps.get_mut(new_kind as usize) {
                    kb.insert(doc_id);
                }
                existing.kind = new_kind;
            }
            existing.ext_id = new_ext;
            existing.size = meta.size;
            existing.mtime_secs = meta.mtime_secs;
        }
    }

    /// O(1) removal by normalized `path_key`.
    pub fn remove_by_path_key(&mut self, path_key: &str) -> bool {
        let Some(doc_id) = self.path_to_doc_id.remove(path_key) else {
            return false;
        };
        self.retire_doc_id(doc_id);
        self.maybe_prune_dead();
        true
    }

    /// Removes all documents whose normalized path starts with `dir_key_prefix` (e.g. `c:\root\sub\`).
    pub fn remove_dir_prefix(&mut self, dir_key_prefix: &str) -> usize {
        let prefix = if dir_key_prefix.ends_with('\\') || dir_key_prefix.ends_with('/') {
            dir_key_prefix.to_string()
        } else {
            format!("{dir_key_prefix}\\")
        };
        let keys: Vec<String> = self
            .path_to_doc_id
            .keys()
            .filter(|k| k.as_str() == dir_key_prefix || k.starts_with(&prefix))
            .cloned()
            .collect();
        let count = keys.len();
        for k in keys {
            if let Some(doc_id) = self.path_to_doc_id.remove(&k) {
                self.retire_doc_id(doc_id);
            }
        }
        if count > 0 {
            self.maybe_prune_dead();
        }
        count
    }

    /// Removes all documents belonging to `root_key`.
    pub fn remove_root_key(&mut self, root_key: &str) -> usize {
        let Some(&target_root_id) = self.root_to_id.get(root_key) else {
            return 0;
        };
        let Some(root_bm) = self.root_bitmaps.remove(&target_root_id) else {
            return 0;
        };
        let doc_ids: Vec<u32> = root_bm.iter().collect();
        let count = doc_ids.len();
        for doc_id in doc_ids {
            self.live_docs.remove(doc_id);
            if let Some(meta) = self.doc_meta.remove(&doc_id)
                && let Some(kb) = self.kind_bitmaps.get_mut(meta.kind as usize)
            {
                kb.remove(doc_id);
            }
            self.dead_since_prune += 1;
        }
        self.path_to_doc_id
            .retain(|_, id| self.live_docs.contains(*id));
        if count > 0 {
            self.maybe_prune_dead();
        }
        count
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }

    fn retire_doc_id(&mut self, doc_id: u32) {
        if self.live_docs.remove(doc_id) {
            self.dead_since_prune += 1;
        }
        if let Some(meta) = self.doc_meta.remove(&doc_id) {
            if let Some(rb) = self.root_bitmaps.get_mut(&meta.root_id) {
                rb.remove(doc_id);
            }
            if let Some(kb) = self.kind_bitmaps.get_mut(meta.kind as usize) {
                kb.remove(doc_id);
            }
        }
    }

    fn remove_doc_id_full(&mut self, doc_id: u32) {
        self.retire_doc_id(doc_id);
        for bm in self.bigrams.values_mut() {
            bm.remove(doc_id);
        }
        for bm in self.unigrams.values_mut() {
            bm.remove(doc_id);
        }
    }

    fn maybe_prune_dead(&mut self) {
        if self.dead_since_prune < 2_000
            || self.dead_since_prune * 4 < self.live_docs.len() as usize
        {
            return;
        }
        self.prune_dead();
    }

    /// Compacts bitmaps by intersecting with `live_docs` and dropping empty entries.
    pub fn prune_dead(&mut self) {
        let live = &self.live_docs;
        self.bigrams.retain(|_, bm| {
            *bm &= live;
            !bm.is_empty()
        });
        self.unigrams.retain(|_, bm| {
            *bm &= live;
            !bm.is_empty()
        });
        self.dead_since_prune = 0;
    }

    /// Runs `optimize` on bitmaps to shrink memory usage after bulk startup ingestion.
    pub fn optimize_memory(&mut self) {
        self.live_docs.optimize();
        for bm in self.root_bitmaps.values_mut() {
            bm.optimize();
        }
        for bm in &mut self.kind_bitmaps {
            bm.optimize();
        }
        for bm in self.bigrams.values_mut() {
            bm.optimize();
        }
        for bm in self.unigrams.values_mut() {
            bm.optimize();
        }
    }

    /// Stage-1 RoaringBitmap candidate search (< 1 ms on 10,000+ docs).
    ///
    /// Supports 1-char, 2-char, 3+ char, mixed queries (e.g. `"電源 ノイズ対策"`),
    /// OR clauses (`a | b`, `a OR b`), quoted phrases, exact 1–2 char `-exclude` bitmap subtraction,
    /// and full metadata filtering (including inline `size:` and `modified:` bounds).
    /// Returns `None` only for regex queries (which cannot be accelerated by literal bigrams).
    pub fn query_candidates(
        &self,
        roots: &[PathBuf],
        query: &SearchQuery,
    ) -> Option<CandidateResult> {
        if query.regex.is_some() {
            return None;
        }
        if self.live_docs.is_empty() || roots.is_empty() || query.include_groups.is_empty() {
            return Some(CandidateResult {
                doc_ids: Vec::new(),
                total_candidates: 0,
            });
        }

        // 1. Resolve allowed root bitmaps
        let mut root_bms: SmallVec<[&RoaringBitmap; 8]> = SmallVec::new();
        let mut seen_root_ids: SmallVec<[u16; 8]> = SmallVec::new();
        for r in roots {
            let rk = normalize_path_key(r);
            if let Some(&rid) = self.root_to_id.get(&rk)
                && !seen_root_ids.contains(&rid)
            {
                seen_root_ids.push(rid);
                if let Some(bm) = self.root_bitmaps.get(&rid)
                    && !bm.is_empty()
                {
                    root_bms.push(bm);
                }
            }
        }
        if root_bms.is_empty() {
            return Some(CandidateResult {
                doc_ids: Vec::new(),
                total_candidates: 0,
            });
        }

        // 2. Resolve allowed ext_ids early
        let mut allowed_exts: SmallVec<[u16; 8]> = SmallVec::new();
        let has_ext_filter = !query.extensions.is_empty();
        if has_ext_filter {
            for ext in &query.extensions {
                if let Some(&eid) = self.ext_to_id.get(ext.as_str())
                    && !allowed_exts.contains(&eid)
                {
                    allowed_exts.push(eid);
                }
            }
            if allowed_exts.is_empty() {
                return Some(CandidateResult {
                    doc_ids: Vec::new(),
                    total_candidates: 0,
                });
            }
        }

        let kind_bm = if query.kind != FileKind::All {
            let kb = &self.kind_bitmaps[file_kind_to_u8(query.kind) as usize];
            if kb.is_empty() {
                return Some(CandidateResult {
                    doc_ids: Vec::new(),
                    total_candidates: 0,
                });
            }
            Some(kb)
        } else {
            None
        };

        // 3. Evaluate each AND group (smallest bitmap first) and union across OR groups
        let mut union_acc: Option<RoaringBitmap> = None;
        for group in &query.include_groups {
            let mut required_bitmaps: SmallVec<[&RoaringBitmap; 16]> = SmallVec::new();
            let mut group_possible = true;
            for term in group {
                let (unis, bis) = extract_query_tokens(term);
                for bg in bis {
                    match self.bigrams.get(&bg) {
                        Some(bm) if !bm.is_empty() => required_bitmaps.push(bm),
                        _ => {
                            group_possible = false;
                            break;
                        }
                    }
                }
                if !group_possible {
                    break;
                }
                for u in unis {
                    match self.unigrams.get(&u) {
                        Some(bm) if !bm.is_empty() => required_bitmaps.push(bm),
                        _ => {
                            group_possible = false;
                            break;
                        }
                    }
                }
                if !group_possible {
                    break;
                }
            }
            if !group_possible || required_bitmaps.is_empty() {
                continue;
            }
            if let Some(kb) = kind_bm {
                required_bitmaps.push(kb);
            }
            if root_bms.len() == 1 {
                required_bitmaps.push(root_bms[0]);
            }
            required_bitmaps.sort_unstable_by_key(|bm| bm.len());

            let mut group_acc = required_bitmaps[0].clone();
            for bm in &required_bitmaps[1..] {
                group_acc &= *bm;
                if group_acc.is_empty() {
                    break;
                }
            }
            if group_acc.is_empty() {
                continue;
            }
            match &mut union_acc {
                Some(acc) => *acc |= &group_acc,
                None => union_acc = Some(group_acc),
            }
        }

        let Some(mut acc) = union_acc else {
            return Some(CandidateResult {
                doc_ids: Vec::new(),
                total_candidates: 0,
            });
        };

        // Always intersect with live_docs so tombstoned docs never leak
        acc &= &self.live_docs;
        if acc.is_empty() {
            return Some(CandidateResult {
                doc_ids: Vec::new(),
                total_candidates: 0,
            });
        }

        // Multi-root union filter
        if root_bms.len() > 1 {
            let mut union_roots = root_bms[0].clone();
            for bm in &root_bms[1..] {
                union_roots |= *bm;
            }
            acc &= &union_roots;
            if acc.is_empty() {
                return Some(CandidateResult {
                    doc_ids: Vec::new(),
                    total_candidates: 0,
                });
            }
        }

        // 4. Exact bitmap subtraction for 1–2 char single-token `-exclude` terms!
        //    (Skipped in case_sensitive mode so Stage-2 performs exact cased verification.)
        if !query.case_sensitive {
            for excl in &query.exclude_terms {
                if let Some(exact_bm) = self.exact_exclude_bitmap(excl) {
                    acc -= exact_bm;
                    if acc.is_empty() {
                        return Some(CandidateResult {
                            doc_ids: Vec::new(),
                            total_candidates: 0,
                        });
                    }
                }
            }
        }

        // 5. Apply compact metadata filters (ext, size, date) and order by mtime DESC
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let (mtime_min, mtime_max) = query.resolved_mtime_bounds(now_secs);
        let (size_min, size_max) = query.resolved_size_bounds();

        let mut scored: Vec<(i64, u32)> = Vec::with_capacity(acc.len() as usize);
        for doc_id in acc.iter() {
            let Some(meta) = self.doc_meta.get(&doc_id) else {
                continue;
            };
            if has_ext_filter && !allowed_exts.contains(&meta.ext_id) {
                continue;
            }
            if let Some(min_t) = mtime_min
                && meta.mtime_secs < min_t
            {
                continue;
            }
            if let Some(max_t) = mtime_max
                && meta.mtime_secs > max_t
            {
                continue;
            }
            if let Some(min_s) = size_min
                && meta.size < min_s
            {
                continue;
            }
            if let Some(max_s) = size_max
                && meta.size > max_s
            {
                continue;
            }
            scored.push((meta.mtime_secs, doc_id));
        }

        let total_candidates = scored.len();
        scored.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let doc_ids = scored.into_iter().map(|(_, id)| id).collect();

        Some(CandidateResult {
            doc_ids,
            total_candidates,
        })
    }

    /// Returns an exact bitmap for a single non-whitespace 1-char or 2-char exclude term.
    fn exact_exclude_bitmap(&self, term: &str) -> Option<&RoaringBitmap> {
        let mut chars: SmallVec<[char; 4]> = SmallVec::new();
        let mut saw_ws = false;
        for_each_normalized_char(term, |c| {
            if c.is_whitespace() || c.is_control() {
                saw_ws = true;
            } else if chars.len() < 3 {
                chars.push(c);
            }
        });
        if saw_ws {
            return None;
        }
        match chars.as_slice() {
            [c] => self.unigrams.get(&(*c as u32)),
            [c1, c2] => self.bigrams.get(&pack_bigram(*c1, *c2)),
            _ => None,
        }
    }
}

#[inline]
fn pack_bigram(c1: char, c2: char) -> u64 {
    ((c1 as u64) << 32) | (c2 as u64)
}

#[inline]
fn for_each_normalized_char(s: &str, mut f: impl FnMut(char)) {
    for c in s.chars() {
        if c.is_ascii() {
            f(c.to_ascii_lowercase());
        } else if !c.is_uppercase() {
            f(c);
        } else {
            for lc in c.to_lowercase() {
                f(lc);
            }
        }
    }
}

/// Extracts query tokens for a single include term (possibly a multi-word quoted phrase):
/// - Every adjacent non-whitespace pair becomes a bigram.
/// - Any standalone 1-char non-whitespace run becomes a unigram.
fn extract_query_tokens(term: &str) -> (SmallVec<[u32; 4]>, SmallVec<[u64; 8]>) {
    let mut unigrams: SmallVec<[u32; 4]> = SmallVec::new();
    let mut bigrams: SmallVec<[u64; 8]> = SmallVec::new();

    let mut run_len = 0usize;
    let mut prev: Option<char> = None;

    for_each_normalized_char(term, |c| {
        if c.is_whitespace() || c.is_control() {
            if run_len == 1
                && let Some(p) = prev
            {
                let u = p as u32;
                if !unigrams.contains(&u) {
                    unigrams.push(u);
                }
            }
            run_len = 0;
            prev = None;
            return;
        }
        if let Some(p) = prev {
            let bg = pack_bigram(p, c);
            if !bigrams.contains(&bg) {
                bigrams.push(bg);
            }
        }
        prev = Some(c);
        run_len += 1;
    });

    if run_len == 1
        && let Some(p) = prev
    {
        let u = p as u32;
        if !unigrams.contains(&u) {
            unigrams.push(u);
        }
    }

    (unigrams, bigrams)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::search::parse_query;
    use crate::core::types::{DateFilter, SearchScope, SizeFilter};
    use std::time::Instant;

    #[test]
    fn supports_1char_2char_mixed_and_not_updates_and_deletes() {
        let mut idx = BigramIndex::new();
        let root = PathBuf::from(r"C:\Docs");
        let root_key = normalize_path_key(&root);

        let mk = |name: &str, kind: FileKind, ext: &str, mtime: i64| BigramDocMeta {
            path_key: normalize_path_key(&root.join(name)),
            root_key: root_key.clone(),
            ext: ext.to_string(),
            kind,
            size: 1024,
            mtime_secs: mtime,
        };

        idx.upsert_document(
            1,
            mk("power.pdf", FileKind::Pdf, "pdf", 100),
            "電源回路のノイズ対策と放熱設計ガイド",
        );
        idx.upsert_document(
            2,
            mk("drawing.md", FileKind::Text, "md", 200),
            "図面レビュー: 電源ラインと基板外形確認（旧版）",
        );
        idx.upsert_document(
            3,
            mk("thermal.txt", FileKind::Text, "txt", 300),
            "熱解析シミュレーションレポート 24V DC-DC",
        );

        // 1-char Japanese kanji ("熱")
        let q1 = parse_query(
            "熱",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let r1 = idx.query_candidates(std::slice::from_ref(&root), &q1).unwrap();
        assert_eq!(r1.doc_ids, vec![3, 1]); // ordered by mtime DESC

        // 2-char Japanese ("電源") with 2-char exact exclusion ("-旧版")
        let q2 = parse_query(
            "電源 -旧版",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let r2 = idx.query_candidates(std::slice::from_ref(&root), &q2).unwrap();
        assert_eq!(r2.doc_ids, vec![1]);

        // Mixed 2-char + 5-char query ("電源 ノイズ対策")
        let q3 = parse_query(
            "電源 ノイズ対策",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let r3 = idx.query_candidates(std::slice::from_ref(&root), &q3).unwrap();
        assert_eq!(r3.doc_ids, vec![1]);

        // Update doc 1 with new doc_id 4 (removes "ノイズ対策", adds "図面")
        idx.upsert_document(
            4,
            mk("power.pdf", FileKind::Pdf, "pdf", 400),
            "電源回路の図面改訂版",
        );
        let r_old = idx.query_candidates(std::slice::from_ref(&root), &q3).unwrap();
        assert!(r_old.doc_ids.is_empty());

        let q_zumen = parse_query(
            "図面",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let r_zumen = idx.query_candidates(std::slice::from_ref(&root), &q_zumen).unwrap();
        assert_eq!(r_zumen.doc_ids, vec![4, 2]);

        // Delete drawing.md
        assert!(idx.remove_by_path_key(&normalize_path_key(&root.join("drawing.md"))));
        let r_after = idx.query_candidates(std::slice::from_ref(&root), &q_zumen).unwrap();
        assert_eq!(r_after.doc_ids, vec![4]);
    }

    #[test]
    fn benchmark_10k_japanese_docs_bigram_candidates_sub_millisecond() {
        const N: u32 = 10_000;
        let root = PathBuf::from(r"C:\CorpDocs");
        let root_key = normalize_path_key(&root);

        let topics = [
            "機械加工公差と表面粗さ仕様書 アルミニウム筐体設計チェックリスト",
            "ファームウェア通信プロトコル CANバス フレーム定義と再送制御",
            "品質保証工程監査レポート 検査治具キャリブレーション履歴",
            "生産計画とサプライチェーン在庫管理 部品調達リードタイム表",
            "顧客サポートFAQ ソフトウェア更新手順とログ収集方法",
            "光学センサ校正データ 測定環境温度湿度ログ解析結果",
        ];

        let docs: Vec<(u32, BigramDocMeta, String)> = (1..=N)
            .map(|id| {
                let mut text = format!("文書番号 DOC-{id:05}\n{}\n", topics[(id as usize) % topics.len()]);
                if id % 200 == 0 {
                    // 50 docs contain 電源 + 回路
                    text.push_str("電源回路のDC-DCコンバータ設計基準およびリップル評価結果。\n");
                    if id % 400 == 0 {
                        // 25 of them also contain 旧版
                        text.push_str("備考: 旧版ドラフトのため参照専用。\n");
                    }
                }
                if id % 500 == 0 {
                    text.push_str("図面改訂履歴とノイズ対策フィルタ定数一覧。\n");
                }
                let kind = if id % 5 == 0 {
                    FileKind::Pdf
                } else {
                    FileKind::Text
                };
                let ext = if id % 5 == 0 { "pdf" } else { "md" };
                let meta = BigramDocMeta {
                    path_key: normalize_path_key(&root.join(format!("doc_{id:05}.{ext}"))),
                    root_key: root_key.clone(),
                    ext: ext.to_string(),
                    kind,
                    size: 4096,
                    mtime_secs: 1_750_000_000 + id as i64,
                };
                (id, meta, text)
            })
            .collect();

        let t_build = Instant::now();
        let mut idx = BigramIndex::new();
        idx.insert_batch_parallel(docs);
        idx.optimize_memory();
        let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;
        let mem_mb = idx.estimated_memory_bytes() as f64 / (1024.0 * 1024.0);
        eprintln!(
            "[BENCH B3 Stage1] 10k docs build = {build_ms:.1} ms, est memory = {mem_mb:.2} MB"
        );

        let q = parse_query(
            "電源 回路 -旧版",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();

        let _ = idx.query_candidates(std::slice::from_ref(&root), &q);
        let runs = 50;
        let t0 = Instant::now();
        let mut last = Vec::new();
        for _ in 0..runs {
            last = idx.query_candidates(std::slice::from_ref(&root), &q).unwrap().doc_ids;
        }
        let avg_ms = t0.elapsed().as_secs_f64() * 1000.0 / runs as f64;
        eprintln!(
            "[BENCH B3 Stage1] 10k docs '電源 回路 -旧版' candidates avg = {avg_ms:.4} ms (hits={})",
            last.len()
        );
        assert_eq!(last.len(), 25);
        #[cfg(not(debug_assertions))]
        assert!(
            avg_ms < 1.0,
            "Stage-1 bitmap filtering took {avg_ms:.4} ms, expected < 1.0 ms"
        );
    }

    #[test]
    fn supports_or_clauses_and_inline_size_modified_filters() {
        let mut idx = BigramIndex::new();
        let root = PathBuf::from(r"C:\Docs");
        let root_key = normalize_path_key(&root);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        idx.upsert_document(
            1,
            BigramDocMeta {
                path_key: normalize_path_key(&root.join("big_power.md")),
                root_key: root_key.clone(),
                ext: "md".into(),
                kind: FileKind::Text,
                size: 12 * 1024 * 1024,
                mtime_secs: now - 3600,
            },
            "電源回路の仕様書",
        );
        idx.upsert_document(
            2,
            BigramDocMeta {
                path_key: normalize_path_key(&root.join("small_thermal.md")),
                root_key: root_key.clone(),
                ext: "md".into(),
                kind: FileKind::Text,
                size: 100 * 1024,
                mtime_secs: now - 20 * 86_400,
            },
            "放熱設計と熱解析メモ",
        );

        let q_or = parse_query(
            "電源 OR 熱解析",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let res_or = idx.query_candidates(std::slice::from_ref(&root), &q_or).unwrap();
        assert_eq!(res_or.doc_ids, vec![1, 2]);

        let q_filtered = parse_query(
            "電源 OR 熱解析 size:>10mb modified:7d",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let res_f = idx
            .query_candidates(std::slice::from_ref(&root), &q_filtered)
            .unwrap();
        assert_eq!(res_f.doc_ids, vec![1]);
    }
}
