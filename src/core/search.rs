use std::collections::HashMap;
use std::ops::Range;

use regex::{Regex, RegexBuilder};

use crate::core::types::{
    DateFilter, FileKind, HitSource, SearchHit, SearchScope, SizeFilter, normalize_path_key,
};

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub include_terms: Vec<String>,
    pub exclude_terms: Vec<String>,
    pub extensions: Vec<String>,
    pub regex: Option<Regex>,
    /// Precompiled case-insensitive literal regexes for `include_terms` (avoids per-hit `to_lowercase()`).
    pub include_regexes: Vec<Regex>,
    /// Precompiled case-insensitive literal regexes for `exclude_terms`.
    pub exclude_regexes: Vec<Regex>,
    /// Precompiled combined matcher used by `find_match_ranges` and `build_snippet`.
    pub highlight_regex: Option<Regex>,
    pub scope: SearchScope,
    pub kind: FileKind,
    pub date_filter: DateFilter,
    pub size_filter: SizeFilter,
}

impl SearchQuery {
    pub fn has_text_criteria(&self) -> bool {
        !self.include_terms.is_empty() || self.regex.is_some()
    }
}

/// Parses a user query string supporting AND tokens, `"quoted phrases"`, `-exclude`,
/// `ext:pdf,docx` inline filters, and optional case-insensitive regex mode.
pub fn parse_query(
    raw: &str,
    use_regex: bool,
    scope: SearchScope,
    kind: FileKind,
    date_filter: DateFilter,
    size_filter: SizeFilter,
    extra_ext_filter: &str,
) -> Result<SearchQuery, String> {
    let mut extensions: Vec<String> = extra_ext_filter
        .split([',', ';', ' '])
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    if use_regex {
        let trimmed = raw.trim();
        let regex = if trimmed.is_empty() {
            None
        } else {
            let re = RegexBuilder::new(trimmed)
                .case_insensitive(true)
                .build()
                .map_err(|e| format!("Invalid regex: {e}"))?;
            Some(re)
        };
        return Ok(SearchQuery {
            include_terms: Vec::new(),
            exclude_terms: Vec::new(),
            extensions,
            highlight_regex: regex.clone(),
            regex,
            include_regexes: Vec::new(),
            exclude_regexes: Vec::new(),
            scope,
            kind,
            date_filter,
            size_filter,
        });
    }

    let mut include_terms = Vec::new();
    let mut exclude_terms = Vec::new();

    for token in tokenize_query(raw) {
        if let Some(ext_spec) = token
            .strip_prefix("ext:")
            .or_else(|| token.strip_prefix("EXT:"))
        {
            for e in ext_spec.split(',') {
                let clean = e.trim().trim_start_matches('.').to_ascii_lowercase();
                if !clean.is_empty() && !extensions.contains(&clean) {
                    extensions.push(clean);
                }
            }
        } else if let Some(excl) = token.strip_prefix('-') {
            if !excl.is_empty() {
                exclude_terms.push(excl.to_lowercase());
            }
        } else if !token.is_empty() {
            include_terms.push(token.to_lowercase());
        }
    }

    let include_regexes: Vec<Regex> = include_terms
        .iter()
        .filter_map(|t| {
            RegexBuilder::new(&regex::escape(t))
                .case_insensitive(true)
                .build()
                .ok()
        })
        .collect();
    let exclude_regexes: Vec<Regex> = exclude_terms
        .iter()
        .filter_map(|t| {
            RegexBuilder::new(&regex::escape(t))
                .case_insensitive(true)
                .build()
                .ok()
        })
        .collect();
    let highlight_regex = if include_terms.is_empty() {
        None
    } else {
        let pattern = include_terms
            .iter()
            .filter(|t| !t.is_empty())
            .map(|t| regex::escape(t))
            .collect::<Vec<_>>()
            .join("|");
        if pattern.is_empty() {
            None
        } else {
            RegexBuilder::new(&pattern)
                .case_insensitive(true)
                .build()
                .ok()
        }
    };

    Ok(SearchQuery {
        include_terms,
        exclude_terms,
        extensions,
        regex: None,
        include_regexes,
        exclude_regexes,
        highlight_regex,
        scope,
        kind,
        date_filter,
        size_filter,
    })
}

fn tokenize_query(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in raw.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                if !in_quotes && !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Checks whether a text haystack matches all positive/negative/regex conditions of `query`
/// using precompiled matchers (zero full-string `to_lowercase()` allocations).
pub fn matches_text_query(haystack: &str, query: &SearchQuery) -> bool {
    if let Some(re) = &query.regex {
        return re.is_match(haystack);
    }
    if !query.exclude_regexes.is_empty() {
        for excl in &query.exclude_regexes {
            if excl.is_match(haystack) {
                return false;
            }
        }
    } else if !query.exclude_terms.is_empty() {
        let lower = haystack.to_lowercase();
        for excl in &query.exclude_terms {
            if lower.contains(excl.as_str()) {
                return false;
            }
        }
    }

    if !query.include_regexes.is_empty() {
        for inc in &query.include_regexes {
            if !inc.is_match(haystack) {
                return false;
            }
        }
    } else if !query.include_terms.is_empty() {
        let lower = haystack.to_lowercase();
        for inc in &query.include_terms {
            if !lower.contains(inc.as_str()) {
                return false;
            }
        }
    }
    true
}

/// Merges filename index results and content search results into a single ranked list.
pub fn merge_hybrid_hits(
    filename_hits: Vec<SearchHit>,
    content_hits: Vec<SearchHit>,
    max_results: usize,
) -> Vec<SearchHit> {
    let mut map: HashMap<String, SearchHit> = HashMap::new();

    for hit in filename_hits {
        let key = normalize_path_key(&hit.path);
        map.insert(key, hit);
    }

    for hit in content_hits {
        let key = normalize_path_key(&hit.path);
        if let Some(existing) = map.get_mut(&key) {
            existing.source = HitSource::Both;
            existing.score += 50;
            if existing.snippet.is_none() {
                existing.snippet = hit.snippet;
            }
            existing.is_scanned_pdf = existing.is_scanned_pdf || hit.is_scanned_pdf;
        } else {
            map.insert(key, hit);
        }
    }

    let mut merged: Vec<SearchHit> = map.into_values().collect();
    merged.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.mtime_secs.cmp(&a.mtime_secs))
            .then_with(|| a.filename.cmp(&b.filename))
    });
    merged.truncate(max_results);
    merged
}

/// Finds all non-overlapping UTF-8 byte ranges in `text` matching `query` (for right-pane highlighting & F3 jump).
/// Reuses the precompiled `highlight_regex` on `SearchQuery` without recompiling per document.
pub fn find_match_ranges(text: &str, query: &SearchQuery) -> Vec<Range<usize>> {
    if text.is_empty() || !query.has_text_criteria() {
        return Vec::new();
    }

    let Some(re) = query.highlight_regex.as_ref().or(query.regex.as_ref()) else {
        return Vec::new();
    };

    let mut raw_ranges: Vec<Range<usize>> = Vec::new();
    for m in re.find_iter(text).take(5000) {
        if m.start() < m.end() {
            raw_ranges.push(m.start()..m.end());
        }
    }

    // Merge any overlapping ranges (defensive)
    raw_ranges.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(raw_ranges.len());
    for r in raw_ranges {
        if let Some(last) = merged.last_mut()
            && r.start < last.end
        {
            last.end = last.end.max(r.end);
            continue;
        }
        merged.push(r);
    }
    merged
}

/// Builds a concise single-line snippet around the first match using the precompiled matcher,
/// prefixing with the nearest `[P.N]` / `[SheetName]` / `[Slide N]` section marker when present.
pub fn build_snippet(content: &str, query: &SearchQuery) -> Option<String> {
    let re = query.highlight_regex.as_ref().or(query.regex.as_ref())?;
    let first = re.find(content)?;
    if first.start() >= first.end() {
        return None;
    }

    let section_prefix = find_enclosing_section_marker(content, first.start());

    // Collect ~32 chars before and ~90 chars after the first match
    let before = &content[..first.start()];
    let after = &content[first.start()..];
    let start_byte = before
        .char_indices()
        .rev()
        .nth(32)
        .map_or(0, |(idx, _)| idx);
    let end_offset = after
        .char_indices()
        .nth(90)
        .map_or(after.len(), |(idx, _)| idx);
    let end_byte = first.start() + end_offset;

    let raw_slice = &content[start_byte..end_byte];
    let compacted: String = raw_slice
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    let mut snippet = String::new();
    if let Some(sec) = section_prefix
        && !compacted.starts_with(sec)
    {
        snippet.push_str(sec);
        snippet.push(' ');
    }
    if start_byte > 0 {
        snippet.push('…');
    }
    snippet.push_str(&compacted);
    if end_byte < content.len() {
        snippet.push('…');
    }
    Some(snippet)
}

fn find_enclosing_section_marker(content: &str, byte_pos: usize) -> Option<&str> {
    let prefix = &content[..byte_pos.min(content.len())];
    for line in prefix.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() <= 48 {
            return Some(trimmed);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parses_and_exclude_ext_and_quotes() {
        let q = parse_query(
            r#""電源 設計" ext:pdf,docx -old マイコン"#,
            false,
            SearchScope::All,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        assert_eq!(q.include_terms, vec!["電源 設計", "マイコン"]);
        assert_eq!(q.exclude_terms, vec!["old"]);
        assert_eq!(q.extensions, vec!["pdf", "docx"]);
    }

    #[test]
    fn snippet_includes_page_marker_and_match_ranges_work() {
        let content = "[P.2]\nシステム全体のブロック図と電源回路の詳細説明をここに記載します。";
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
        let ranges = find_match_ranges(content, &q);
        assert_eq!(ranges.len(), 1);
        assert_eq!(&content[ranges[0].clone()], "電源回路");

        let snip = build_snippet(content, &q).unwrap();
        assert!(snip.starts_with("[P.2] "));
        assert!(!snip.starts_with("[P.2] [P.2]"));
        assert!(snip.contains("電源回路"));
    }

    #[test]
    fn regex_and_hybrid_merge_rank_both_highest() {
        let q = parse_query(
            r"rev\.\d+",
            true,
            SearchScope::All,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        assert!(matches_text_query("電源基板 Rev.3 議事録", &q));
        assert!(!matches_text_query("電源基板 議事録", &q));

        let fn_hit = SearchHit::new(
            PathBuf::from(r"C:\tmp\spec.pdf"),
            "spec.pdf".into(),
            "spec.pdf".into(),
            FileKind::Pdf,
            1200,
            100,
            HitSource::Filename,
            None,
            false,
            85,
        );
        let body_hit = SearchHit::new(
            PathBuf::from(r"C:\tmp\spec.pdf"),
            "spec.pdf".into(),
            "spec.pdf".into(),
            FileKind::Pdf,
            1200,
            100,
            HitSource::Content,
            Some("[P.1] 電源回路".into()),
            false,
            60,
        );
        let other_body = SearchHit::new(
            PathBuf::from(r"C:\tmp\notes.md"),
            "notes.md".into(),
            "notes.md".into(),
            FileKind::Text,
            500,
            200,
            HitSource::Content,
            Some("電源回路メモ".into()),
            false,
            60,
        );

        let merged = merge_hybrid_hits(vec![fn_hit], vec![body_hit, other_body], 50);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].filename, "spec.pdf");
        assert_eq!(merged[0].source, HitSource::Both);
        assert_eq!(merged[0].snippet.as_deref(), Some("[P.1] 電源回路"));
    }

    #[test]
    fn precompiled_regex_matchers_handle_include_exclude_and_snippets() {
        let q = parse_query(
            "Power 設計 -draft",
            false,
            SearchScope::All,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        assert_eq!(q.include_regexes.len(), 2);
        assert_eq!(q.exclude_regexes.len(), 1);
        assert!(q.highlight_regex.is_some());

        assert!(matches_text_query("POWER回路の設計書", &q));
        assert!(!matches_text_query("POWER回路の設計書 DRAFT版", &q));
        assert!(!matches_text_query("設計書のみ", &q));

        let text = "先頭ダミー\nPOWER回路の設計ガイドです";
        let ranges = find_match_ranges(text, &q);
        assert_eq!(ranges.len(), 2);
        assert_eq!(&text[ranges[0].clone()], "POWER");
        assert_eq!(&text[ranges[1].clone()], "設計");

        let snip = build_snippet(text, &q).unwrap();
        assert!(snip.contains("POWER"));
    }
}
