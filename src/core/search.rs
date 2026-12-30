use std::collections::HashMap;
use std::ops::Range;

use chrono::{Local, NaiveDate, TimeZone};
use regex::{Regex, RegexBuilder};

use crate::core::types::{
    DateFilter, FileKind, HitSource, SearchHit, SearchScope, SizeFilter, SortOrder,
    normalize_path_key,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComparisonOp {
    Gt,
    Gte,
    Lt,
    Lte,
    Eq,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeConstraint {
    pub op: ComparisonOp,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifiedFilter {
    /// Modified within the last `secs` seconds relative to `now_secs`.
    WithinSecs(i64),
    /// Modified since local start of today.
    Today,
    /// Absolute timestamp range comparison (`min_inclusive`, `max_inclusive`).
    Range {
        min_inclusive: Option<i64>,
        max_inclusive: Option<i64>,
    },
}

impl ModifiedFilter {
    pub fn bounds(self, now_secs: i64) -> (Option<i64>, Option<i64>) {
        match self {
            Self::WithinSecs(secs) => (Some(now_secs.saturating_sub(secs)), None),
            Self::Today => {
                let today_start = Local::now()
                    .date_naive()
                    .and_hms_opt(0, 0, 0)
                    .and_then(|ndt| Local.from_local_datetime(&ndt).earliest())
                    .map(|dt| dt.timestamp())
                    .unwrap_or_else(|| now_secs.saturating_sub(86_400));
                (Some(today_start), None)
            }
            Self::Range {
                min_inclusive,
                max_inclusive,
            } => (min_inclusive, max_inclusive),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchQuery {
    /// Flattened positive include terms across all OR groups (preserves case if `case_sensitive`).
    pub include_terms: Vec<String>,
    /// DNF OR-of-AND positive term groups (e.g. `a b OR c` -> `[["a", "b"], ["c"]]`).
    pub include_groups: Vec<Vec<String>>,
    pub exclude_terms: Vec<String>,
    pub extensions: Vec<String>,
    /// Lowercased `/`-normalized path fragments from `path:` / `dir:`.
    pub path_filters: Vec<String>,
    pub size_constraints: Vec<SizeConstraint>,
    pub modified_filters: Vec<ModifiedFilter>,
    pub case_sensitive: bool,
    pub regex: Option<Regex>,
    /// Precompiled literal regexes for flattened `include_terms`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub include_regexes: Vec<Regex>,
    /// Precompiled literal regexes grouped by OR clause (`include_groups`).
    pub include_group_regexes: Vec<Vec<Regex>>,
    /// Precompiled literal regexes for `exclude_terms`.
    pub exclude_regexes: Vec<Regex>,
    /// Precompiled combined matcher used by `find_match_ranges`, `build_snippet`, and result highlighting.
    pub highlight_regex: Option<Regex>,
    pub scope: SearchScope,
    pub kind: FileKind,
    pub date_filter: DateFilter,
    pub size_filter: SizeFilter,
}

impl SearchQuery {
    pub fn has_text_criteria(&self) -> bool {
        !self.include_groups.is_empty() || self.regex.is_some()
    }

    pub fn is_or_query(&self) -> bool {
        self.include_groups.len() > 1
    }

    /// Resolves combined `(min_inclusive, max_inclusive)` byte bounds from sidebar `size_filter`
    /// and inline `size:` constraints for zero-allocation hot-loop filtering.
    pub fn resolved_size_bounds(&self) -> (Option<u64>, Option<u64>) {
        const MB: u64 = 1024 * 1024;
        let (mut min_b, mut max_b): (Option<u64>, Option<u64>) = match self.size_filter {
            SizeFilter::Any => (None, None),
            SizeFilter::Under1Mb => (None, Some(MB - 1)),
            SizeFilter::Mb1To10 => (Some(MB), Some(10 * MB)),
            SizeFilter::Over10Mb => (Some(10 * MB + 1), None),
        };

        for c in &self.size_constraints {
            match c.op {
                ComparisonOp::Gt => {
                    let lo = c.bytes.saturating_add(1);
                    min_b = Some(min_b.map_or(lo, |cur| cur.max(lo)));
                }
                ComparisonOp::Gte => {
                    min_b = Some(min_b.map_or(c.bytes, |cur| cur.max(c.bytes)));
                }
                ComparisonOp::Lt => {
                    if c.bytes == 0 {
                        // Impossible constraint (`size < 0`)
                        min_b = Some(1);
                        max_b = Some(0);
                    } else {
                        let hi = c.bytes - 1;
                        max_b = Some(max_b.map_or(hi, |cur| cur.min(hi)));
                    }
                }
                ComparisonOp::Lte => {
                    max_b = Some(max_b.map_or(c.bytes, |cur| cur.min(c.bytes)));
                }
                ComparisonOp::Eq => {
                    min_b = Some(min_b.map_or(c.bytes, |cur| cur.max(c.bytes)));
                    max_b = Some(max_b.map_or(c.bytes, |cur| cur.min(c.bytes)));
                }
            }
        }
        (min_b, max_b)
    }

    /// Resolves combined `(min_inclusive, max_inclusive)` Unix timestamp bounds from sidebar
    /// `date_filter` and inline `modified:` constraints.
    pub fn resolved_mtime_bounds(&self, now_secs: i64) -> (Option<i64>, Option<i64>) {
        let mut min_t = self.date_filter.cutoff_unix_secs(now_secs);
        let mut max_t: Option<i64> = None;

        for mf in &self.modified_filters {
            let (lo, hi) = mf.bounds(now_secs);
            if let Some(l) = lo {
                min_t = Some(min_t.map_or(l, |cur| cur.max(l)));
            }
            if let Some(h) = hi {
                max_t = Some(max_t.map_or(h, |cur| cur.min(h)));
            }
        }
        (min_t, max_t)
    }

    pub fn matches_path(&self, rel_path: &str) -> bool {
        if self.path_filters.is_empty() {
            return true;
        }
        let norm = rel_path.replace('\\', "/").to_lowercase();
        self.path_filters.iter().all(|p| norm.contains(p.as_str()))
    }
}

/// Backward-compatible query parser (case-insensitive).
#[cfg_attr(not(test), allow(dead_code))]
pub fn parse_query(
    raw: &str,
    use_regex: bool,
    scope: SearchScope,
    kind: FileKind,
    date_filter: DateFilter,
    size_filter: SizeFilter,
    extra_ext_filter: &str,
) -> Result<SearchQuery, String> {
    parse_query_with_options(
        raw,
        use_regex,
        false,
        scope,
        kind,
        date_filter,
        size_filter,
        extra_ext_filter,
    )
}

/// Parses a user query string supporting:
/// - Space-separated AND tokens & `"quoted phrases"`
/// - `OR` / `|` disjunctions (e.g. `foo | bar`, `a b OR c d`)
/// - `-exclude` negation
/// - `ext:pdf,docx` extension filters
/// - `path:<fragment>` / `dir:<fragment>` path substring filters
/// - `size:>10mb` / `size:<500kb` (`b`/`kb`/`mb`/`gb`)
/// - `modified:7d` / `modified:24h` / `modified:today` / `modified:>2026-01-01`
/// - `case_sensitive` (`Aa`) toggle & optional regex mode
#[allow(clippy::too_many_arguments)]
pub fn parse_query_with_options(
    raw: &str,
    use_regex: bool,
    case_sensitive: bool,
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
                .case_insensitive(!case_sensitive)
                .build()
                .map_err(|e| format!("Invalid regex: {e}"))?;
            Some(re)
        };
        return Ok(SearchQuery {
            include_terms: Vec::new(),
            include_groups: Vec::new(),
            exclude_terms: Vec::new(),
            extensions,
            path_filters: Vec::new(),
            size_constraints: Vec::new(),
            modified_filters: Vec::new(),
            case_sensitive,
            highlight_regex: regex.clone(),
            regex,
            include_regexes: Vec::new(),
            include_group_regexes: Vec::new(),
            exclude_regexes: Vec::new(),
            scope,
            kind,
            date_filter,
            size_filter,
        });
    }

    let mut include_groups: Vec<Vec<String>> = Vec::new();
    let mut current_group: Vec<String> = Vec::new();
    let mut exclude_terms: Vec<String> = Vec::new();
    let mut path_filters: Vec<String> = Vec::new();
    let mut size_constraints: Vec<SizeConstraint> = Vec::new();
    let mut modified_filters: Vec<ModifiedFilter> = Vec::new();

    for tok in tokenize_query(raw) {
        if !tok.quoted && (tok.text == "|" || tok.text == "OR") {
            if !current_group.is_empty() {
                include_groups.push(std::mem::take(&mut current_group));
            }
            continue;
        }

        if !tok.quoted {
            if let Some(ext_spec) = strip_prefix_ascii_ci(&tok.text, "ext:") {
                for e in ext_spec.split(',') {
                    let clean = e.trim().trim_start_matches('.').to_ascii_lowercase();
                    if !clean.is_empty() && !extensions.contains(&clean) {
                        extensions.push(clean);
                    }
                }
                continue;
            }
            if let Some(path_spec) = strip_prefix_ascii_ci(&tok.text, "path:")
                .or_else(|| strip_prefix_ascii_ci(&tok.text, "dir:"))
            {
                let clean = path_spec
                    .trim_matches('"')
                    .replace('\\', "/")
                    .trim()
                    .to_lowercase();
                if !clean.is_empty() && !path_filters.contains(&clean) {
                    path_filters.push(clean);
                }
                continue;
            }
            if let Some(size_spec) = strip_prefix_ascii_ci(&tok.text, "size:") {
                let spec = size_spec.trim();
                if !spec.is_empty() {
                    let constraint = parse_size_constraint(spec)?;
                    size_constraints.push(constraint);
                }
                continue;
            }
            if let Some(mod_spec) = strip_prefix_ascii_ci(&tok.text, "modified:")
                .or_else(|| strip_prefix_ascii_ci(&tok.text, "mtime:"))
            {
                let spec = mod_spec.trim();
                if !spec.is_empty() {
                    let filter = parse_modified_filter(spec)?;
                    modified_filters.push(filter);
                }
                continue;
            }
            if let Some(excl) = tok.text.strip_prefix('-') {
                if !excl.is_empty() {
                    let term = if case_sensitive {
                        excl.to_string()
                    } else {
                        excl.to_lowercase()
                    };
                    exclude_terms.push(term);
                }
                continue;
            }
        }

        if !tok.text.is_empty() {
            let term = if case_sensitive {
                tok.text
            } else {
                tok.text.to_lowercase()
            };
            current_group.push(term);
        }
    }

    if !current_group.is_empty() {
        include_groups.push(current_group);
    }

    let mut include_terms: Vec<String> = Vec::new();
    for g in &include_groups {
        for t in g {
            if !include_terms.contains(t) {
                include_terms.push(t.clone());
            }
        }
    }

    let build_literal_re = |t: &str| {
        RegexBuilder::new(&regex::escape(t))
            .case_insensitive(!case_sensitive)
            .build()
            .ok()
    };

    let include_group_regexes: Vec<Vec<Regex>> = include_groups
        .iter()
        .map(|g| g.iter().filter_map(|t| build_literal_re(t)).collect())
        .collect();
    let include_regexes: Vec<Regex> = include_terms
        .iter()
        .filter_map(|t| build_literal_re(t))
        .collect();
    let exclude_regexes: Vec<Regex> = exclude_terms
        .iter()
        .filter_map(|t| build_literal_re(t))
        .collect();

    let highlight_regex = if include_terms.is_empty() {
        None
    } else {
        // Longer terms first so compound keywords highlight intact before shorter substrings.
        let mut sorted: Vec<&String> = include_terms.iter().filter(|t| !t.is_empty()).collect();
        sorted.sort_by_key(|a| std::cmp::Reverse(a.len()));
        let pattern = sorted
            .into_iter()
            .map(|t| regex::escape(t))
            .collect::<Vec<_>>()
            .join("|");
        if pattern.is_empty() {
            None
        } else {
            RegexBuilder::new(&pattern)
                .case_insensitive(!case_sensitive)
                .build()
                .ok()
        }
    };

    Ok(SearchQuery {
        include_terms,
        include_groups,
        exclude_terms,
        extensions,
        path_filters,
        size_constraints,
        modified_filters,
        case_sensitive,
        regex: None,
        include_regexes,
        include_group_regexes,
        exclude_regexes,
        highlight_regex,
        scope,
        kind,
        date_filter,
        size_filter,
    })
}

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s.is_char_boundary(prefix.len()) {
        let (head, tail) = s.split_at(prefix.len());
        if head.eq_ignore_ascii_case(prefix) {
            return Some(tail);
        }
    }
    None
}

fn parse_size_constraint(spec: &str) -> Result<SizeConstraint, String> {
    let (op, rest) = if let Some(r) = spec.strip_prefix(">=") {
        (ComparisonOp::Gte, r)
    } else if let Some(r) = spec.strip_prefix("<=") {
        (ComparisonOp::Lte, r)
    } else if let Some(r) = spec.strip_prefix('>') {
        (ComparisonOp::Gt, r)
    } else if let Some(r) = spec.strip_prefix('<') {
        (ComparisonOp::Lt, r)
    } else if let Some(r) = spec.strip_prefix('=') {
        (ComparisonOp::Eq, r)
    } else {
        (ComparisonOp::Gte, spec)
    };

    let lower = rest.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return Err(format!("Invalid size filter: size:{spec}"));
    }

    let split_at = lower
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(lower.len());
    let (num_str, unit_str) = lower.split_at(split_at);
    let value: f64 = num_str
        .parse()
        .map_err(|_| format!("Invalid size value: size:{spec}"))?;
    if !value.is_finite() || value < 0.0 {
        return Err(format!("Invalid size value: size:{spec}"));
    }

    let mult: f64 = match unit_str.trim() {
        "" | "b" => 1.0,
        "k" | "kb" => 1024.0,
        "m" | "mb" => 1024.0 * 1024.0,
        "g" | "gb" => 1024.0 * 1024.0 * 1024.0,
        _ => return Err(format!("Unknown size unit '{unit_str}' in size:{spec}")),
    };

    let bytes = (value * mult).round().clamp(0.0, u64::MAX as f64) as u64;
    Ok(SizeConstraint { op, bytes })
}

fn parse_modified_filter(spec: &str) -> Result<ModifiedFilter, String> {
    let lower = spec.trim().to_ascii_lowercase();
    if lower == "today" {
        return Ok(ModifiedFilter::Today);
    }
    if lower == "yesterday" {
        return Ok(ModifiedFilter::WithinSecs(2 * 86_400));
    }

    // Relative duration: 7d, 24h, 30m, 2w
    if let Some(last) = lower.chars().last()
        && matches!(last, 'm' | 'h' | 'd' | 'w')
        && lower.len() > 1
    {
        let num_part = &lower[..lower.len() - 1];
        if let Ok(n) = num_part.parse::<i64>()
            && n >= 0
        {
            let secs = match last {
                'm' => n.saturating_mul(60),
                'h' => n.saturating_mul(3_600),
                'd' => n.saturating_mul(86_400),
                'w' => n.saturating_mul(7 * 86_400),
                _ => 0,
            };
            return Ok(ModifiedFilter::WithinSecs(secs));
        }
    }

    // Absolute date comparison: >2026-01-01, >=2026-01-01, <2026-01-01, <=2026-01-01, 2026-01-01
    let (op, date_str) = if let Some(r) = lower.strip_prefix(">=") {
        (ComparisonOp::Gte, r)
    } else if let Some(r) = lower.strip_prefix("<=") {
        (ComparisonOp::Lte, r)
    } else if let Some(r) = lower.strip_prefix('>') {
        (ComparisonOp::Gt, r)
    } else if let Some(r) = lower.strip_prefix('<') {
        (ComparisonOp::Lt, r)
    } else if let Some(r) = lower.strip_prefix('=') {
        (ComparisonOp::Eq, r)
    } else {
        (ComparisonOp::Eq, lower.as_str())
    };

    let date = NaiveDate::parse_from_str(date_str.trim(), "%Y-%m-%d")
        .map_err(|_| format!("Invalid modified filter (use 7d, 24h, today, or >YYYY-MM-DD): modified:{spec}"))?;
    let start_ts = date
        .and_hms_opt(0, 0, 0)
        .and_then(|ndt| Local.from_local_datetime(&ndt).earliest())
        .map(|dt| dt.timestamp())
        .ok_or_else(|| format!("Invalid date: modified:{spec}"))?;
    let end_ts = start_ts.saturating_add(86_400 - 1);

    let filter = match op {
        ComparisonOp::Gt => ModifiedFilter::Range {
            min_inclusive: Some(start_ts.saturating_add(1)),
            max_inclusive: None,
        },
        ComparisonOp::Gte => ModifiedFilter::Range {
            min_inclusive: Some(start_ts),
            max_inclusive: None,
        },
        ComparisonOp::Lt => ModifiedFilter::Range {
            min_inclusive: None,
            max_inclusive: Some(start_ts.saturating_sub(1)),
        },
        ComparisonOp::Lte => ModifiedFilter::Range {
            min_inclusive: None,
            max_inclusive: Some(end_ts),
        },
        ComparisonOp::Eq => ModifiedFilter::Range {
            min_inclusive: Some(start_ts),
            max_inclusive: Some(end_ts),
        },
    };
    Ok(filter)
}

#[derive(Debug, Clone)]
struct QueryToken {
    text: String,
    quoted: bool,
}

fn tokenize_query(raw: &str) -> Vec<QueryToken> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut token_was_quoted = false;

    for ch in raw.chars() {
        match ch {
            '"' => {
                if !in_quotes {
                    // Support prefixed quotes like path:"my folder" or -"exact phrase"
                    if current.is_empty() {
                        token_was_quoted = true;
                    }
                    in_quotes = true;
                } else {
                    in_quotes = false;
                    if !current.is_empty() {
                        tokens.push(QueryToken {
                            text: std::mem::take(&mut current),
                            quoted: token_was_quoted,
                        });
                        token_was_quoted = false;
                    }
                }
            }
            '|' if !in_quotes => {
                if !current.is_empty() {
                    tokens.push(QueryToken {
                        text: std::mem::take(&mut current),
                        quoted: token_was_quoted,
                    });
                    token_was_quoted = false;
                }
                tokens.push(QueryToken {
                    text: "|".to_string(),
                    quoted: false,
                });
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(QueryToken {
                        text: std::mem::take(&mut current),
                        quoted: token_was_quoted,
                    });
                    token_was_quoted = false;
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(QueryToken {
            text: current,
            quoted: token_was_quoted,
        });
    }
    tokens
}

/// Checks whether a text haystack matches all positive/negative/OR/regex conditions of `query`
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
        if query.case_sensitive {
            for excl in &query.exclude_terms {
                if haystack.contains(excl.as_str()) {
                    return false;
                }
            }
        } else {
            let lower = haystack.to_lowercase();
            for excl in &query.exclude_terms {
                if lower.contains(excl.as_str()) {
                    return false;
                }
            }
        }
    }

    if !query.include_group_regexes.is_empty() {
        return query
            .include_group_regexes
            .iter()
            .any(|group| !group.is_empty() && group.iter().all(|re| re.is_match(haystack)));
    }
    if !query.include_groups.is_empty() {
        if query.case_sensitive {
            return query.include_groups.iter().any(|group| {
                !group.is_empty() && group.iter().all(|t| haystack.contains(t.as_str()))
            });
        }
        let lower = haystack.to_lowercase();
        return query
            .include_groups
            .iter()
            .any(|group| !group.is_empty() && group.iter().all(|t| lower.contains(t.as_str())));
    }
    true
}

/// Sorts search results according to the chosen `SortOrder`.
pub fn sort_search_hits(hits: &mut [SearchHit], sort_order: SortOrder) {
    match sort_order {
        SortOrder::Relevance => {
            hits.sort_by(|a, b| {
                b.score
                    .cmp(&a.score)
                    .then_with(|| b.mtime_secs.cmp(&a.mtime_secs))
                    .then_with(|| a.filename.cmp(&b.filename))
            });
        }
        SortOrder::ModifiedDesc => {
            hits.sort_by(|a, b| {
                b.mtime_secs
                    .cmp(&a.mtime_secs)
                    .then_with(|| b.score.cmp(&a.score))
                    .then_with(|| a.filename.cmp(&b.filename))
            });
        }
        SortOrder::SizeDesc => {
            hits.sort_by(|a, b| {
                b.size
                    .cmp(&a.size)
                    .then_with(|| b.score.cmp(&a.score))
                    .then_with(|| a.filename.cmp(&b.filename))
            });
        }
        SortOrder::NameAsc => {
            hits.sort_by(|a, b| {
                a.filename
                    .to_lowercase()
                    .cmp(&b.filename.to_lowercase())
                    .then_with(|| a.rel_path.cmp(&b.rel_path))
            });
        }
    }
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
    sort_search_hits(&mut merged, SortOrder::Relevance);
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
    fn parses_or_path_size_modified_and_case_sensitive() {
        let q = parse_query_with_options(
            r#"Power | Thermal path:hardware/rev4 dir:pcb size:>10mb size:<50mb modified:7d -Draft"#,
            false,
            true,
            SearchScope::All,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();

        assert!(q.is_or_query());
        assert_eq!(q.include_groups, vec![vec!["Power"], vec!["Thermal"]]);
        assert_eq!(q.exclude_terms, vec!["Draft"]);
        assert_eq!(q.path_filters, vec!["hardware/rev4", "pcb"]);
        assert_eq!(q.size_constraints.len(), 2);
        assert_eq!(q.modified_filters.len(), 1);
        assert!(q.case_sensitive);

        // Case-sensitive OR matching
        assert!(matches_text_query("Power supply spec", &q));
        assert!(matches_text_query("Thermal design guide", &q));
        assert!(!matches_text_query("power supply spec", &q));
        assert!(!matches_text_query("Power Draft spec", &q));
        assert!(matches_text_query("Power draft spec", &q));

        // Size bounds
        let (min_b, max_b) = q.resolved_size_bounds();
        assert_eq!(min_b, Some(10 * 1024 * 1024 + 1));
        assert_eq!(max_b, Some(50 * 1024 * 1024 - 1));

        // Path matching
        assert!(q.matches_path("hardware/rev4/pcb/board.pdf"));
        assert!(!q.matches_path("docs/manual.pdf"));

        // OR keyword syntax with AND clauses
        let q_or = parse_query(
            "電源 回路 OR 熱 解析",
            false,
            SearchScope::All,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        assert_eq!(
            q_or.include_groups,
            vec![vec!["電源", "回路"], vec!["熱", "解析"]]
        );
        assert!(matches_text_query("電源回路の検討", &q_or));
        assert!(matches_text_query("熱解析レポート", &q_or));
        assert!(!matches_text_query("電源メモのみ", &q_or));
    }

    #[test]
    fn parses_size_units_and_modified_date_formats() {
        let q_kb = parse_query(
            "size:<500kb modified:24h",
            false,
            SearchScope::All,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        assert_eq!(q_kb.resolved_size_bounds(), (None, Some(500 * 1024 - 1)));
        let (min_t, max_t) = q_kb.resolved_mtime_bounds(1_750_000_000);
        assert_eq!(min_t, Some(1_750_000_000 - 86_400));
        assert_eq!(max_t, None);

        let q_date = parse_query(
            "modified:>2026-01-01 modified:today size:>1gb",
            false,
            SearchScope::All,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        assert_eq!(
            q_date.resolved_size_bounds(),
            (Some(1024 * 1024 * 1024 + 1), None)
        );
        let (d_min, _) = q_date.resolved_mtime_bounds(1_800_000_000);
        assert!(d_min.is_some());

        // Invalid syntax returns clean Err
        assert!(parse_query(
            "size:>abc",
            false,
            SearchScope::All,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .is_err());
        assert!(parse_query(
            "modified:notadate",
            false,
            SearchScope::All,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .is_err());
    }

    #[test]
    fn sort_orders_reorder_hits_deterministically() {
        let h1 = SearchHit::new(
            PathBuf::from(r"C:\a\zeta.md"),
            "zeta.md".into(),
            "zeta.md".into(),
            FileKind::Text,
            500,
            100,
            HitSource::Filename,
            None,
            false,
            95,
        );
        let h2 = SearchHit::new(
            PathBuf::from(r"C:\a\Alpha.pdf"),
            "Alpha.pdf".into(),
            "Alpha.pdf".into(),
            FileKind::Pdf,
            50_000,
            300,
            HitSource::Content,
            None,
            false,
            60,
        );
        let h3 = SearchHit::new(
            PathBuf::from(r"C:\a\mid.rs"),
            "mid.rs".into(),
            "mid.rs".into(),
            FileKind::Code,
            2_000,
            200,
            HitSource::Both,
            None,
            false,
            80,
        );

        let mut hits = vec![h1, h2, h3];

        sort_search_hits(&mut hits, SortOrder::Relevance);
        assert_eq!(hits[0].filename, "zeta.md");
        assert_eq!(hits[1].filename, "mid.rs");

        sort_search_hits(&mut hits, SortOrder::ModifiedDesc);
        assert_eq!(hits[0].filename, "Alpha.pdf");
        assert_eq!(hits[1].filename, "mid.rs");

        sort_search_hits(&mut hits, SortOrder::SizeDesc);
        assert_eq!(hits[0].filename, "Alpha.pdf");
        assert_eq!(hits[1].filename, "mid.rs");

        sort_search_hits(&mut hits, SortOrder::NameAsc);
        assert_eq!(hits[0].filename, "Alpha.pdf");
        assert_eq!(hits[1].filename, "mid.rs");
        assert_eq!(hits[2].filename, "zeta.md");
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
