#![forbid(unsafe_code)]

//! Read-only query planning for the existing mail postings index and FTS5 literals.

// Keep MORROWJ1 encoding, durable acknowledgements, replay and the profile
// lock in the existing storage backend. Electron must stop before Storage::open.
pub use morrow_mail_storage::{
    settle_legacy_checkpoint, Command, LegacySettlement, Storage, Value,
};

use icu_casemap::CaseMapper;
use icu_locid::langid;
use icu_properties::{maps, GeneralCategoryGroup};
use std::{
    borrow::Cow,
    cmp::{Ordering, Reverse},
    collections::{BinaryHeap, HashMap, HashSet},
    fmt::{self, Write},
};
use unicode_normalization::UnicodeNormalization;

const INDEX_CAP: usize = 4000;
const QUERY_CAP: usize = 16;
const TERM_LENGTH: usize = 80;
const SCOPE_PROBE: u64 = 2048;
const ACCOUNT_PROBE: u64 = 8192;
const ACCOUNT_TERM_PROBE: u64 = 65536;

/// Interval (in scanned postings) between cooperative cancellation checks.
pub const CANCEL_CHECK_STRIDE: usize = 256;

/// Error returned by cancellable query planning or postings Top-K scanning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchExecutionError<E> {
    Cancelled,
    Backend(E),
}

impl<E: fmt::Display> fmt::Display for SearchExecutionError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("search cancelled"),
            Self::Backend(err) => fmt::Display::fmt(err, f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for SearchExecutionError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cancelled => None,
            Self::Backend(err) => Some(err),
        }
    }
}

/// Relevance weight for a `message_fts.field` value (matches `build_query` SQL weights).
pub fn field_relevance_weight(field: &str) -> u32 {
    match field {
        "subject" => 6,
        "sender" => 4,
        _ => 1,
    }
}

/// One candidate produced while scanning `message_fts` postings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostingEntry {
    pub message_id: String,
    pub relevance: u32,
    pub sort_ts: i64,
    /// Optional tight upper bound on the relevance of all remaining unscanned postings.
    pub max_remaining_relevance: Option<u32>,
    /// Optional tight bound on `sort_ts` of all remaining unscanned postings within the same
    /// relevance tier (maximum when `ascending == false`, minimum when `ascending == true`).
    pub max_remaining_sort_ts: Option<i64>,
}

/// Bounded Top-K postings scan configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopKOptions {
    pub limit: usize,
    pub ascending: bool,
    pub check_stride: usize,
}

impl TopKOptions {
    pub const fn new(limit: usize) -> Self {
        Self {
            limit,
            ascending: false,
            check_stride: CANCEL_CHECK_STRIDE,
        }
    }
}

/// Result of a bounded Top-K postings scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopKOutcome {
    pub message_ids: Vec<String>,
    pub scanned: usize,
    pub early_terminated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RankedCandidate {
    relevance: u32,
    sort_ts: i64,
    message_id: String,
    ascending: bool,
}

#[inline]
fn cmp_quality_parts(
    rel_a: u32,
    ts_a: i64,
    id_a: &str,
    rel_b: u32,
    ts_b: i64,
    id_b: &str,
    ascending: bool,
) -> Ordering {
    rel_a
        .cmp(&rel_b)
        .then_with(|| if ascending { ts_b.cmp(&ts_a) } else { ts_a.cmp(&ts_b) })
        .then_with(|| if ascending { id_b.cmp(id_a) } else { id_a.cmp(id_b) })
}

#[inline]
fn cmp_score_same_id(
    rel_a: u32,
    ts_a: i64,
    rel_b: u32,
    ts_b: i64,
    ascending: bool,
) -> Ordering {
    rel_a
        .cmp(&rel_b)
        .then_with(|| if ascending { ts_b.cmp(&ts_a) } else { ts_a.cmp(&ts_b) })
}

impl RankedCandidate {
    #[inline]
    fn cmp_quality(&self, other: &Self) -> Ordering {
        cmp_quality_parts(
            self.relevance,
            self.sort_ts,
            &self.message_id,
            other.relevance,
            other.sort_ts,
            &other.message_id,
            self.ascending,
        )
    }
}

impl Ord for RankedCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_quality(other)
    }
}

impl PartialOrd for RankedCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Scan postings with cooperative cancellation every `check_stride` (default `256`) entries
/// and exact Top-K early termination once remaining postings cannot displace the K-th result.
pub fn scan_postings_top_k<E, F>(
    options: TopKOptions,
    is_cancelled: impl Fn() -> bool,
    mut next_posting: F,
) -> Result<TopKOutcome, SearchExecutionError<E>>
where
    F: FnMut() -> Result<Option<PostingEntry>, E>,
{
    if is_cancelled() {
        return Err(SearchExecutionError::Cancelled);
    }
    if options.limit == 0 {
        return Ok(TopKOutcome {
            message_ids: Vec::new(),
            scanned: 0,
            early_terminated: false,
        });
    }

    let stride = if options.check_stride == 0 {
        CANCEL_CHECK_STRIDE
    } else {
        options.check_stride
    };
    let k = options.limit;
    let ascending = options.ascending;

    // Track best score per unique message_id and a min-heap whose peek() is always kept non-stale
    // after every mutation for O(1) K-th threshold pruning with zero clones on rejected postings.
    let mut best_by_id: HashMap<String, (u32, i64)> = HashMap::with_capacity(k.min(1024));
    let mut heap: BinaryHeap<Reverse<RankedCandidate>> = BinaryHeap::with_capacity(k + 1);
    let mut scanned: usize = 0;
    let mut early_terminated = false;

    let prune_stale_top = |heap: &mut BinaryHeap<Reverse<RankedCandidate>>,
                           best: &HashMap<String, (u32, i64)>| {
        while let Some(Reverse(top)) = heap.peek() {
            match best.get(&top.message_id) {
                Some(&(rel, ts)) if rel == top.relevance && ts == top.sort_ts => break,
                _ => {
                    heap.pop();
                }
            }
        }
    };

    loop {
        if scanned > 0 && scanned.is_multiple_of(stride) && is_cancelled() {
            return Err(SearchExecutionError::Cancelled);
        }

        let Some(entry) = next_posting().map_err(SearchExecutionError::Backend)? else {
            break;
        };
        scanned += 1;

        let full = best_by_id.len() >= k;
        // Fast-reject postings <= full k-heap minimum: since every tracked entry is >= worst,
        // such a posting can neither promote a tracked ID nor displace worst (0 hash lookups, 0 clones).
        let fast_rejected = full
            && heap.peek().is_some_and(|Reverse(worst)| {
                cmp_quality_parts(
                    entry.relevance,
                    entry.sort_ts,
                    &entry.message_id,
                    worst.relevance,
                    worst.sort_ts,
                    &worst.message_id,
                    ascending,
                ) != Ordering::Greater
            });

        if !fast_rejected {
            if let Some(slot) = best_by_id.get_mut(&entry.message_id) {
                if cmp_score_same_id(entry.relevance, entry.sort_ts, slot.0, slot.1, ascending)
                    == Ordering::Greater
                {
                    *slot = (entry.relevance, entry.sort_ts);
                    heap.push(Reverse(RankedCandidate {
                        relevance: entry.relevance,
                        sort_ts: entry.sort_ts,
                        message_id: entry.message_id,
                        ascending,
                    }));
                    prune_stale_top(&mut heap, &best_by_id);
                }
            } else {
                if full {
                    if let Some(Reverse(evicted)) = heap.pop() {
                        best_by_id.remove(&evicted.message_id);
                    }
                }
                best_by_id.insert(entry.message_id.clone(), (entry.relevance, entry.sort_ts));
                heap.push(Reverse(RankedCandidate {
                    relevance: entry.relevance,
                    sort_ts: entry.sort_ts,
                    message_id: entry.message_id,
                    ascending,
                }));
                prune_stale_top(&mut heap, &best_by_id);
            }
        }

        if entry.max_remaining_relevance.is_some() && best_by_id.len() >= k {
            if let Some(Reverse(worst)) = heap.peek() {
                let can_early_stop = match entry.max_remaining_relevance {
                    Some(rem_rel) if rem_rel < worst.relevance => true,
                    Some(rem_rel) if rem_rel == worst.relevance => {
                        entry.max_remaining_sort_ts.is_some_and(|rem_ts| {
                            if ascending {
                                rem_ts > worst.sort_ts
                            } else {
                                rem_ts < worst.sort_ts
                            }
                        })
                    }
                    _ => false,
                };
                if can_early_stop {
                    early_terminated = true;
                    break;
                }
            }
        }
    }

    let mut ranked: Vec<RankedCandidate> = best_by_id
        .into_iter()
        .map(|(message_id, (relevance, sort_ts))| RankedCandidate {
            relevance,
            sort_ts,
            message_id,
            ascending,
        })
        .collect();
    ranked.sort_by(|a, b| b.cmp_quality(a));
    ranked.truncate(k);

    Ok(TopKOutcome {
        message_ids: ranked.into_iter().map(|c| c.message_id).collect(),
        scanned,
        early_terminated,
    })
}

/// Cancellable variant of [`build_query`] that aborts before or between SQLite cardinality probes.
pub fn build_query_cancellable<E>(
    options: &Search<'_>,
    is_cancelled: impl Fn() -> bool,
    mut count: impl FnMut(&str, &[Value]) -> Result<u64, E>,
) -> Result<Option<Query>, SearchExecutionError<E>> {
    if is_cancelled() {
        return Err(SearchExecutionError::Cancelled);
    }
    build_query(options, |sql, bindings| {
        if is_cancelled() {
            return Err(SearchExecutionError::Cancelled);
        }
        let n = count(sql, bindings).map_err(SearchExecutionError::Backend)?;
        if is_cancelled() {
            return Err(SearchExecutionError::Cancelled);
        }
        Ok(n)
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct InspectedTerms {
    pub tokens: Vec<String>,
    pub overlong: usize,
}

/// Fold as the Node index does. Adjacent CJK letters stay in the same term.
pub fn inspect_terms(text: &str) -> InspectedTerms {
    inspect(text, usize::MAX)
}

/// Terms to insert for one prepared subject, sender or body field.
pub fn index_terms(text: &str) -> Vec<String> {
    inspect(text, INDEX_CAP).tokens
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3040}'..='\u{30FF}'
            | '\u{3100}'..='\u{312F}'
            | '\u{31A0}'..='\u{31BF}'
            | '\u{31F0}'..='\u{31FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            // Covers CJK Unified Ideographs Ext B–F, Ext I (U+2EBF0..=U+2EE5F) & Compat Supp.
            | '\u{20000}'..='\u{2FA1F}'
            // Covers CJK Unified Ideographs Ext G–H.
            | '\u{30000}'..='\u{323AF}'
    )
}

fn is_hangul_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{1100}'..='\u{11FF}'
            | '\u{3130}'..='\u{318F}'
            | '\u{A960}'..='\u{A97F}'
            | '\u{AC00}'..='\u{D7FB}'
    )
}

fn is_hangul_syllable_start(ch: char) -> bool {
    matches!(
        ch,
        '\u{1100}'..='\u{115F}'
            | '\u{3130}'..='\u{318F}'
            | '\u{A960}'..='\u{A97F}'
            | '\u{AC00}'..='\u{D7A3}'
    )
}

fn is_hangul_continuation_jamo(ch: char) -> bool {
    matches!(ch, '\u{1160}'..='\u{11FF}' | '\u{D7B0}'..='\u{D7FB}')
}

fn is_cjk_or_hangul(ch: char) -> bool {
    is_cjk_char(ch) || is_hangul_char(ch)
}

fn fold_text(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        if !text.bytes().any(|b| b.is_ascii_uppercase()) {
            return Cow::Borrowed(text);
        }
        return Cow::Owned(text.to_ascii_lowercase());
    }
    thread_local! {
        static CASE_MAPPER: CaseMapper = CaseMapper::new();
    }
    let normalized: String = text.nfkc().collect();
    let lowered = CASE_MAPPER
        .with(|mapper| mapper.lowercase_to_string(&normalized, &langid!("und")));
    Cow::Owned(
        lowered
            .nfd()
            .filter(|&ch| !unicode_normalization::char::is_combining_mark(ch))
            .collect(),
    )
}

#[inline]
fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.encode_utf16().count()
    }
}

fn word_runs(folded: &str) -> impl Iterator<Item = &str> {
    let categories = maps::general_category();
    const WORD: GeneralCategoryGroup =
        GeneralCategoryGroup::Letter.union(GeneralCategoryGroup::Number);
    folded
        .split(move |ch: char| {
            if ch.is_ascii() {
                !ch.is_ascii_alphanumeric()
            } else {
                !WORD.contains(categories.get(ch))
            }
        })
        .filter(|term| !term.is_empty())
}

fn clip_utf16(s: &str, max_units: usize) -> &str {
    let mut units = 0;
    for (idx, ch) in s.char_indices() {
        let next = units + ch.len_utf16();
        if next > max_units {
            return &s[..idx];
        }
        units = next;
    }
    s
}

fn clip_utf16_syllable_safe(s: &str, max_units: usize) -> &str {
    let clipped = clip_utf16(s, max_units);
    let end = clipped.len();
    if end < s.len()
        && s[end..]
            .chars()
            .next()
            .is_some_and(is_hangul_continuation_jamo)
    {
        if let Some((start_idx, _)) = clipped
            .char_indices()
            .rev()
            .find(|&(idx, ch)| idx > 0 && is_hangul_syllable_start(ch))
        {
            return &s[..start_idx];
        }
    }
    clipped
}

fn is_cjk_suffix_start(prev: char, ch: char) -> bool {
    if is_hangul_continuation_jamo(ch) {
        return false;
    }
    is_cjk_char(ch)
        || is_cjk_char(prev)
        || is_hangul_syllable_start(ch)
        || (is_hangul_char(prev) && !is_hangul_char(ch))
        || prev.is_numeric() != ch.is_numeric()
}

/// Terms to insert into `message_fts` when indexing live mail, preserving all
/// primary `index_terms` tokens (splitting overlong CJK/Hangul runs into bounded
/// syllable-safe chunks) and adding CJK/Hangul/mixed-token suffix tokens within
/// `INDEX_CAP` and `TERM_LENGTH`.
pub fn index_terms_with_cjk_substrings(text: &str) -> Vec<String> {
    let folded = fold_text(text);
    let folded_is_ascii = folded.is_ascii();
    let mut tokens = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut cjk_words: Vec<&str> = Vec::new();

    for word in word_runs(&folded) {
        if tokens.len() >= INDEX_CAP {
            break;
        }
        let has_cjk = !folded_is_ascii && !word.is_ascii() && word.chars().any(is_cjk_or_hangul);
        if utf16_len(word) <= TERM_LENGTH {
            if seen.insert(word) {
                tokens.push(word.to_owned());
                if has_cjk {
                    cjk_words.push(word);
                }
            }
        } else if has_cjk {
            let mut rest = word;
            while !rest.is_empty() && tokens.len() < INDEX_CAP {
                let chunk = clip_utf16_syllable_safe(rest, TERM_LENGTH);
                if chunk.is_empty() {
                    break;
                }
                if seen.insert(chunk) {
                    tokens.push(chunk.to_owned());
                }
                rest = &rest[chunk.len()..];
            }
            cjk_words.push(word);
        }
    }

    if tokens.len() >= INDEX_CAP {
        return tokens;
    }

    'outer: for word in cjk_words {
        let mut iter = word.char_indices();
        let Some((_, mut prev)) = iter.next() else {
            continue;
        };
        for (byte_idx, ch) in iter {
            let is_start = is_cjk_suffix_start(prev, ch);
            prev = ch;
            if !is_start {
                continue;
            }
            let suffix = clip_utf16_syllable_safe(&word[byte_idx..], TERM_LENGTH);
            if !suffix.is_empty() && seen.insert(suffix) {
                tokens.push(suffix.to_owned());
                if tokens.len() >= INDEX_CAP {
                    break 'outer;
                }
            }
        }
    }
    tokens
}

fn extract_query_terms(query: &str, cap: usize) -> Vec<String> {
    let folded = fold_text(query);
    let mut tokens = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for word in word_runs(&folded) {
        if tokens.len() >= cap {
            break;
        }
        if utf16_len(word) <= TERM_LENGTH {
            if seen.insert(word) {
                tokens.push(word.to_owned());
            }
        } else if !word.is_ascii() && word.chars().any(is_cjk_or_hangul) {
            let mut rest = word;
            while !rest.is_empty() && tokens.len() < cap {
                let chunk = clip_utf16_syllable_safe(rest, TERM_LENGTH);
                if chunk.is_empty() {
                    break;
                }
                if seen.insert(chunk) {
                    tokens.push(chunk.to_owned());
                }
                rest = &rest[chunk.len()..];
            }
        }
    }
    tokens
}

fn inspect(text: &str, cap: usize) -> InspectedTerms {
    let folded = fold_text(text);
    let mut inspected = InspectedTerms::default();
    let mut seen = HashSet::new();
    for term in word_runs(&folded) {
        if utf16_len(term) > TERM_LENGTH {
            inspected.overlong += 1;
        } else if seen.insert(term) {
            inspected.tokens.push(term.to_owned());
            if inspected.tokens.len() == cap {
                break;
            }
        }
    }
    inspected
}

/// A whole FTS5 phrase to pass as a bound MATCH parameter.
pub fn fts5_phrase(text: &str) -> Option<String> {
    // SQLite's FTS5 lexer treats NUL as the end of the expression.
    (!text.contains('\0')).then(|| format!("\"{}\"", text.replace('"', "\"\"")))
}

fn prefix_upper(term: &str) -> String {
    for (index, ch) in term.char_indices().rev() {
        let next = match ch {
            // Skip UTF-16 surrogates (U+D800..=U+DFFF) so U+D7FF steps directly to U+E000.
            '\u{D7FF}' => Some('\u{E000}'),
            char::MAX => None,
            _ => char::from_u32(ch as u32 + 1),
        };
        if let Some(next) = next {
            let mut upper = term[..index].to_owned();
            upper.push(next);
            return upper;
        }
    }
    format!("{term}\u{10ffff}")
}

#[derive(Clone, Copy)]
pub enum SortField {
    Date,
    Sender,
    Recipient,
    Subject,
}

#[derive(Default)]
pub struct Search<'a> {
    pub query: &'a str,
    pub tokens: Option<&'a [String]>,
    pub account: Option<&'a str>,
    pub account_required: bool,
    pub folder: Option<&'a str>,
    /// Validated UTC bounds from the caller's calendar, with an exclusive end.
    pub date_from: Option<&'a str>,
    pub date_before: Option<&'a str>,
    /// Requires the connection's existing `morrow_to_me` function.
    pub filter_to_me: bool,
    pub sort: Option<SortField>,
    pub ascending: bool,
    /// For recipient sorting, requires the existing `morrow_first_draft_to` function.
    pub include_draft_to: bool,
    pub timeline: bool,
    pub limit: Option<f64>,
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn parse_ascii_uint(part: &str) -> Option<i64> {
    (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        .then(|| part.parse::<i64>().ok())
        .flatten()
}

/// Parse an ISO-8601 / RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS(.sss)?(Z|±HH:MM|±HHMM)`)
/// into Unix epoch milliseconds.
fn parse_iso_utc_ms(iso: &str) -> Option<i64> {
    let s = iso.trim();
    let (date_part, time_and_tz) = s.split_once('T').or_else(|| s.split_once('t'))?;
    let mut d = date_part.split('-');
    let year = parse_ascii_uint(d.next()?)?;
    let month = parse_ascii_uint(d.next()?)?;
    let day = parse_ascii_uint(d.next()?)?;
    if d.next().is_some()
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        return None;
    }
    let (time_part, signed_offset_secs) = if let Some(stripped) = time_and_tz
        .strip_suffix('Z')
        .or_else(|| time_and_tz.strip_suffix('z'))
    {
        (stripped, 0_i64)
    } else {
        let tz_idx = time_and_tz.rfind(['+', '-'])?;
        let (tp, tz) = time_and_tz.split_at(tz_idx);
        let sign = if tz.starts_with('+') { 1_i64 } else { -1_i64 };
        let tz_digits = &tz[1..];
        if !tz_digits.is_ascii() {
            return None;
        }
        let (off_h_str, off_m_str) = if tz_digits.len() == 5 && tz_digits.as_bytes()[2] == b':' {
            (&tz_digits[0..2], &tz_digits[3..5])
        } else if tz_digits.len() == 4 {
            (&tz_digits[0..2], &tz_digits[2..4])
        } else {
            return None;
        };
        let off_hour = parse_ascii_uint(off_h_str)?;
        let off_min = parse_ascii_uint(off_m_str)?;
        if off_hour > 23 || off_min > 59 || (sign < 0 && off_hour == 0 && off_min == 0) {
            return None;
        }
        (tp, sign * (off_hour * 3_600 + off_min * 60))
    };
    let (hms, frac) = match time_part.split_once('.') {
        Some((h, f)) => (h, Some(f)),
        None => (time_part, None),
    };
    let mut t = hms.split(':');
    let hour = parse_ascii_uint(t.next()?)?;
    let minute = parse_ascii_uint(t.next()?)?;
    let second = parse_ascii_uint(t.next()?)?;
    if t.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=59).contains(&second)
    {
        return None;
    }
    let ms: i64 = match frac {
        None => 0,
        Some(f) if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) => return None,
        Some(f) => {
            let mut val: i64 = 0;
            let bytes = f.as_bytes();
            for i in 0..3 {
                val = val * 10 + i64::from(bytes.get(i).copied().unwrap_or(b'0') - b'0');
            }
            val
        }
    };
    // Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let local_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    let utc_secs = local_secs.checked_sub(signed_offset_secs)?;
    utc_secs.checked_mul(1_000)?.checked_add(ms)
}

pub struct Query {
    pub sql: String,
    pub bindings: Vec<Value>,
}

fn count_terms<E>(
    token: &str,
    upper: &str,
    limit: u64,
    count: &mut impl FnMut(&str, &[Value]) -> Result<u64, E>,
) -> Result<u64, E> {
    count(
        "SELECT COUNT(*) FROM (SELECT 1 FROM message_fts WHERE term >= ? AND term < ? LIMIT ?)",
        &[
            token.to_owned().into(),
            upper.to_owned().into(),
            (limit as i64).into(),
        ],
    )
}

fn count_subject_terms<E>(
    token: &str,
    upper: &str,
    limit: u64,
    count: &mut impl FnMut(&str, &[Value]) -> Result<u64, E>,
) -> Result<u64, E> {
    count(
        "SELECT COUNT(*) FROM (SELECT 1 FROM message_fts WHERE term >= ? AND term < ? AND field = 'subject' LIMIT ?)",
        &[
            token.to_owned().into(),
            upper.to_owned().into(),
            (limit as i64).into(),
        ],
    )
}

/// Select ordered message IDs. Run the probes and result against the same read
/// snapshot. The caller owns row projection and search excerpts.
pub fn build_query<E>(
    options: &Search<'_>,
    mut count: impl FnMut(&str, &[Value]) -> Result<u64, E>,
) -> Result<Option<Query>, E> {
    let account = options.account.filter(|value| !value.is_empty());
    let folder = options.folder.filter(|value| !value.is_empty());
    if options.account_required && account.is_none() {
        return Ok(None);
    }

    let extracted;
    let tokens = match options.tokens {
        Some(tokens) => tokens,
        None => {
            extracted = extract_query_terms(options.query, QUERY_CAP);
            &extracted
        }
    };
    let mut terms = Vec::new();
    for token in tokens
        .iter()
        .filter(|term| !term.is_empty() && term.encode_utf16().count() <= TERM_LENGTH)
        .take(QUERY_CAP)
    {
        let upper = prefix_upper(token);
        let size = count_terms(token, &upper, SCOPE_PROBE + 1, &mut count)?;
        terms.push((size, token.as_str(), upper));
    }
    terms.sort_by_key(|term| term.0);
    let Some((seed, rest)) = terms.split_first() else {
        return Ok(None);
    };

    let mut account_first = false;
    let mut account_size: Option<u64> = None;
    if let Some(account) = account {
        let size = count(
            "SELECT COUNT(*) FROM (SELECT 1 FROM messages WHERE account_id = ? LIMIT ?)",
            &[account.to_owned().into(), (ACCOUNT_PROBE as i64 + 1).into()],
        )?;
        account_size = Some(size);
        account_first = size < seed.0;
        if !account_first && size <= ACCOUNT_PROBE && seed.0 > SCOPE_PROBE {
            let threshold = ACCOUNT_TERM_PROBE.min(size * 8);
            account_first = count_terms(seed.1, &seed.2, threshold + 1, &mut count)? > threshold;
        }
    }

    let has_date_bounds = options.date_from.is_some() || options.date_before.is_some();
    let (date_from_ms, date_before_ms) = if has_date_bounds {
        let parsed_from = options.date_from.and_then(parse_iso_utc_ms);
        let parsed_before = options.date_before.and_then(parse_iso_utc_ms);
        let can_use_ms = (options.date_from.is_none() || parsed_from.is_some())
            && (options.date_before.is_none() || parsed_before.is_some());
        if can_use_ms {
            // Confirm `list_sort_ts` holds epoch milliseconds (not synthetic small counters)
            // before pushing down range bounds onto `list_sort_ts`.
            let non_epoch = count(
                "SELECT EXISTS (SELECT 1 FROM messages WHERE date_source IS NOT 'unknown' AND list_sort_ts < 100000000000 AND date_iso >= '1974-01-01' LIMIT 1)",
                &[],
            )?;
            if non_epoch == 0 {
                (parsed_from, parsed_before)
            } else {
                (None, None)
            }
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    let push_message_scope = |alias: &str,
                              out: &mut String,
                              params: &mut Vec<Value>,
                              include_account: bool,
                              disqualify_account_index: bool| {
        if include_account {
            if let Some(value) = account {
                let prefix = if disqualify_account_index { "+" } else { "" };
                write!(out, " AND {prefix}{alias}.account_id = ?").unwrap();
                params.push(value.to_owned().into());
            }
        }
        if let Some(value) = folder {
            write!(out, " AND {alias}.folder_path = ?").unwrap();
            params.push(value.to_owned().into());
        }
        if has_date_bounds {
            write!(out, " AND {alias}.date_source IS NOT 'unknown'").unwrap();
            if let Some(ms) = date_from_ms {
                write!(out, " AND {alias}.list_sort_ts >= ?").unwrap();
                params.push(ms.into());
            } else if let Some(value) = options.date_from {
                write!(out, " AND julianday({alias}.date_iso) >= julianday(?)").unwrap();
                params.push(value.to_owned().into());
            }
            if let Some(ms) = date_before_ms {
                write!(out, " AND {alias}.list_sort_ts < ?").unwrap();
                params.push(ms.into());
            } else if let Some(value) = options.date_before {
                write!(out, " AND julianday({alias}.date_iso) < julianday(?)").unwrap();
                params.push(value.to_owned().into());
            }
        }
    };

    let limit = if options.timeline {
        1001
    } else {
        options
            .limit
            .filter(|n| n.is_finite())
            .unwrap_or(100.0)
            .clamp(1.0, 100.0) as i64
    };

    let high_freq_date_sort =
        !account_first && seed.0 > SCOPE_PROBE && matches!(options.sort, Some(SortField::Date));
    let high_freq_single_relevance =
        !account_first && seed.0 > SCOPE_PROBE && options.sort.is_none() && rest.is_empty();
    let high_freq_multi_relevance =
        !account_first && seed.0 > SCOPE_PROBE && options.sort.is_none() && !rest.is_empty();

    if high_freq_date_sort {
        let mut bindings = Vec::new();
        let mut m_filters = String::new();
        push_message_scope("m", &mut m_filters, &mut bindings, true, folder.is_none());
        if options.filter_to_me {
            m_filters.push_str(" AND EXISTS (SELECT 1 FROM accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)");
        }
        let mut exists_clauses = String::from(
            " AND EXISTS (SELECT 1 FROM message_fts f WHERE f.message_id = m.id AND f.term >= ? AND f.term < ?)",
        );
        bindings.extend([seed.1.to_owned().into(), seed.2.clone().into()]);
        for (_, token, upper) in rest {
            exists_clauses.push_str(
                " AND EXISTS (SELECT 1 FROM message_fts f WHERE f.message_id = m.id AND f.term >= ? AND f.term < ?)",
            );
            bindings.extend([(*token).to_owned().into(), upper.clone().into()]);
        }
        let direction = if options.ascending { "ASC" } else { "DESC" };
        bindings.push(limit.into());
        let sql = format!(
            "SELECT m.id AS message_key
              FROM messages m
              CROSS JOIN accounts connected ON connected.id = m.account_id
              WHERE 1=1{m_filters}{exists_clauses}
              ORDER BY m.list_sort_ts {direction}, m.id {direction} LIMIT ?"
        );
        return Ok(Some(Query { sql, bindings }));
    }

    if high_freq_single_relevance {
        let subj_size = count_subject_terms(seed.1, &seed.2, SCOPE_PROBE + 1, &mut count)?;
        if subj_size > SCOPE_PROBE {
            // High-frequency subject tier: walk messages in list_sort_ts DESC order across
            // subject (6) -> sender (4) -> body (1), stopping as soon as LIMIT is satisfied
            // without materializing a full-postings GROUP BY temp B-tree.
            let mut bindings = Vec::new();
            let mut subj_filters = String::new();
            push_message_scope("m", &mut subj_filters, &mut bindings, true, folder.is_none());
            if options.filter_to_me {
                subj_filters.push_str(" AND EXISTS (SELECT 1 FROM accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)");
            }
            bindings.extend([
                seed.1.to_owned().into(),
                seed.2.clone().into(),
                limit.into(),
            ]);

            bindings.push(limit.into());
            let mut sender_filters = String::new();
            push_message_scope(
                "m",
                &mut sender_filters,
                &mut bindings,
                true,
                folder.is_none(),
            );
            if options.filter_to_me {
                sender_filters.push_str(" AND EXISTS (SELECT 1 FROM accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)");
            }
            bindings.extend([
                seed.1.to_owned().into(),
                seed.2.clone().into(),
                limit.into(),
            ]);

            bindings.push(limit.into());
            let mut lo_filters = String::new();
            push_message_scope("m", &mut lo_filters, &mut bindings, true, folder.is_none());
            if options.filter_to_me {
                lo_filters.push_str(" AND EXISTS (SELECT 1 FROM accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)");
            }
            bindings.extend([
                seed.1.to_owned().into(),
                seed.2.clone().into(),
                limit.into(),
                limit.into(),
            ]);

            let sql = format!(
                "WITH search_subj AS MATERIALIZED (
                   SELECT m.id AS message_key, m.list_sort_ts AS sort_key, 6 AS relevance
                   FROM messages m
                   CROSS JOIN accounts connected ON connected.id = m.account_id
                   WHERE 1=1{subj_filters}
                     AND EXISTS (
                       SELECT 1 FROM message_fts f
                       WHERE f.message_id = m.id AND f.term >= ? AND f.term < ? AND f.field = 'subject'
                     )
                   ORDER BY m.list_sort_ts DESC, m.id DESC LIMIT ?
                 ), search_sender AS MATERIALIZED (
                   SELECT m.id AS message_key, m.list_sort_ts AS sort_key, 4 AS relevance
                   FROM messages m
                   CROSS JOIN accounts connected ON connected.id = m.account_id
                   WHERE (SELECT COUNT(*) FROM search_subj) < ?{sender_filters}
                     AND EXISTS (
                       SELECT 1 FROM message_fts f
                       WHERE f.message_id = m.id AND f.term >= ? AND f.term < ? AND f.field = 'sender'
                     )
                     AND +m.id NOT IN (SELECT message_key FROM search_subj)
                   ORDER BY m.list_sort_ts DESC, m.id DESC LIMIT ?
                 ), search_lo AS MATERIALIZED (
                   SELECT m.id AS message_key, m.list_sort_ts AS sort_key, 1 AS relevance
                   FROM messages m
                   CROSS JOIN accounts connected ON connected.id = m.account_id
                   WHERE (SELECT COUNT(*) FROM search_subj) + (SELECT COUNT(*) FROM search_sender) < ?{lo_filters}
                     AND EXISTS (
                       SELECT 1 FROM message_fts f
                       WHERE f.message_id = m.id AND f.term >= ? AND f.term < ?
                     )
                     AND +m.id NOT IN (SELECT message_key FROM search_subj)
                     AND +m.id NOT IN (SELECT message_key FROM search_sender)
                   ORDER BY m.list_sort_ts DESC, m.id DESC LIMIT ?
                 ), search_page AS MATERIALIZED (
                   SELECT message_key, sort_key, relevance FROM (
                     SELECT message_key, sort_key, relevance FROM search_subj
                     UNION ALL
                     SELECT message_key, sort_key, relevance FROM search_sender
                     UNION ALL
                     SELECT message_key, sort_key, relevance FROM search_lo
                   )
                   ORDER BY relevance DESC, sort_key DESC, message_key DESC LIMIT ?
                 ) SELECT message_key FROM search_page ORDER BY relevance DESC, sort_key DESC, message_key DESC"
            );
            return Ok(Some(Query { sql, bindings }));
        }

        // Low/moderate subject postings + high-frequency body postings: only group subject/sender
        // in search_hi_seed (skipping body postings completely) and probe body matches lazily in
        // list_sort_ts DESC order only if search_hi did not fill LIMIT.
        let mut bindings = vec![seed.1.to_owned().into(), seed.2.clone().into()];
        let mut hi_filters = String::new();
        push_message_scope("m", &mut hi_filters, &mut bindings, true, false);
        if options.filter_to_me {
            hi_filters.push_str(" AND EXISTS (SELECT 1 FROM accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)");
        }
        bindings.push(limit.into());

        bindings.push(limit.into());
        let mut lo_filters = String::new();
        push_message_scope("m", &mut lo_filters, &mut bindings, true, folder.is_none());
        if options.filter_to_me {
            lo_filters.push_str(" AND EXISTS (SELECT 1 FROM accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)");
        }
        bindings.extend([
            seed.1.to_owned().into(),
            seed.2.clone().into(),
            limit.into(),
            limit.into(),
        ]);

        let sql = format!(
            "WITH search_hi_seed AS MATERIALIZED (
               SELECT f.message_id, MAX(CASE f.field WHEN 'subject' THEN 6 ELSE 4 END) AS weight
               FROM message_fts f
               WHERE f.term >= ? AND f.term < ? AND f.field IN ('subject', 'sender')
               GROUP BY +f.message_id
             ), search_hi AS MATERIALIZED (
               SELECT m.id AS message_key, m.list_sort_ts AS sort_key, t0.weight AS relevance
               FROM search_hi_seed t0
               CROSS JOIN messages m ON m.id = t0.message_id
               CROSS JOIN accounts connected ON connected.id = m.account_id
               WHERE t0.weight >= 4{hi_filters}
               ORDER BY relevance DESC, sort_key DESC, message_key DESC LIMIT ?
             ), search_lo AS MATERIALIZED (
               SELECT m.id AS message_key, m.list_sort_ts AS sort_key, 1 AS relevance
               FROM messages m
               CROSS JOIN accounts connected ON connected.id = m.account_id
               WHERE (SELECT COUNT(*) FROM search_hi) < ?{lo_filters}
                 AND EXISTS (
                   SELECT 1 FROM message_fts f
                   WHERE f.message_id = m.id AND f.term >= ? AND f.term < ?
                 )
                 AND +m.id NOT IN (SELECT message_key FROM search_hi)
               ORDER BY m.list_sort_ts DESC, m.id DESC LIMIT ?
             ), search_page AS MATERIALIZED (
               SELECT message_key, sort_key, relevance FROM (
                 SELECT message_key, sort_key, relevance FROM search_hi
                 UNION ALL
                 SELECT message_key, sort_key, relevance FROM search_lo
               )
               ORDER BY relevance DESC, sort_key DESC, message_key DESC LIMIT ?
             ) SELECT message_key FROM search_page ORDER BY relevance DESC, sort_key DESC, message_key DESC"
        );
        return Ok(Some(Query { sql, bindings }));
    }

    if high_freq_multi_relevance {
        let mut all_subj_high_freq =
            count_subject_terms(seed.1, &seed.2, SCOPE_PROBE + 1, &mut count)? > SCOPE_PROBE;
        if all_subj_high_freq {
            for (_, token, upper) in rest {
                if count_subject_terms(token, upper, SCOPE_PROBE + 1, &mut count)? <= SCOPE_PROBE {
                    all_subj_high_freq = false;
                    break;
                }
            }
        }
        if all_subj_high_freq {
            // Every term has >SCOPE_PROBE subject postings: try the maximum relevance tier
            // (all terms in subject -> relevance = 6 * term_count) in list_sort_ts DESC order.
            // If that fills LIMIT, the fallback CTEs evaluate (SELECT COUNT(*) FROM search_max) < ?
            // as false and scan 0 rows; otherwise fallback computes exact full relevance.
            let max_rel = 6 * (1 + rest.len() as i64);
            let mut bindings = Vec::new();
            let mut max_filters = String::new();
            push_message_scope("m", &mut max_filters, &mut bindings, true, folder.is_none());
            if options.filter_to_me {
                max_filters.push_str(" AND EXISTS (SELECT 1 FROM accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)");
            }
            let mut max_exists = String::from(
                " AND EXISTS (SELECT 1 FROM message_fts f WHERE f.message_id = m.id AND f.term >= ? AND f.term < ? AND f.field = 'subject')",
            );
            bindings.extend([seed.1.to_owned().into(), seed.2.clone().into()]);
            for (_, token, upper) in rest {
                max_exists.push_str(
                    " AND EXISTS (SELECT 1 FROM message_fts f WHERE f.message_id = m.id AND f.term >= ? AND f.term < ? AND f.field = 'subject')",
                );
                bindings.extend([(*token).to_owned().into(), upper.clone().into()]);
            }
            bindings.push(limit.into());

            // Fallback CTEs (only scanned when COUNT(*) FROM search_max < limit).
            bindings.push(limit.into());
            bindings.extend([seed.1.to_owned().into(), seed.2.clone().into()]);
            let mut fb_scope = String::new();
            push_message_scope("scoped", &mut fb_scope, &mut bindings, true, false);
            let fb_seed_from = if fb_scope.is_empty() {
                "message_fts f"
            } else {
                "message_fts f CROSS JOIN messages scoped ON scoped.id = f.message_id"
            };
            let mut sql = format!(
                "WITH search_max AS MATERIALIZED (
                   SELECT m.id AS message_key, m.list_sort_ts AS sort_key, {max_rel} AS relevance
                   FROM messages m
                   CROSS JOIN accounts connected ON connected.id = m.account_id
                   WHERE 1=1{max_filters}{max_exists}
                   ORDER BY m.list_sort_ts DESC, m.id DESC LIMIT ?
                 ), search_seed AS MATERIALIZED (
                   SELECT f.message_id, MAX(CASE f.field WHEN 'subject' THEN 6 WHEN 'sender' THEN 4 ELSE 1 END) AS weight
                   FROM {fb_seed_from}
                   WHERE (SELECT COUNT(*) FROM search_max) < ?
                     AND f.term >= ? AND f.term < ?{fb_scope}
                   GROUP BY +f.message_id
                 )"
            );
            let mut joins = String::new();
            let mut rank = String::from("t0.weight");
            for (index, (_, token, upper)) in rest.iter().enumerate() {
                let number = index + 1;
                write!(
                    sql,
                    ", search_term_{number} AS MATERIALIZED (
                       SELECT f.message_id, MAX(CASE f.field WHEN 'subject' THEN 6 WHEN 'sender' THEN 4 ELSE 1 END) AS weight
                       FROM message_fts f
                       WHERE (SELECT COUNT(*) FROM search_max) < ?
                         AND f.term >= ? AND f.term < ?
                       GROUP BY +f.message_id
                     )"
                )
                .unwrap();
                bindings.push(limit.into());
                bindings.extend([(*token).to_owned().into(), upper.clone().into()]);
                write!(
                    joins,
                    " CROSS JOIN search_term_{number} t{number} ON t{number}.message_id = t0.message_id"
                )
                .unwrap();
                write!(rank, " + t{number}.weight").unwrap();
            }

            let mut fb_filters = vec!["(SELECT COUNT(*) FROM search_max) < ?"];
            bindings.push(limit.into());
            if let Some(account) = account {
                fb_filters.push("m.account_id = ?");
                bindings.push(account.to_owned().into());
            }
            if options.filter_to_me {
                fb_filters.push("EXISTS (SELECT 1 FROM accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)");
            }
            let fb_where = format!(" WHERE {}", fb_filters.join(" AND "));
            bindings.push(limit.into());
            bindings.push(limit.into());
            bindings.push(limit.into());
            bindings.push(limit.into());

            write!(
                sql,
                ", search_fallback AS MATERIALIZED (
                   SELECT m.id AS message_key, m.list_sort_ts AS sort_key, ({rank}) AS relevance
                   FROM search_seed t0{joins} CROSS JOIN messages m ON m.id = t0.message_id
                   CROSS JOIN accounts connected ON connected.id = m.account_id{fb_where}
                   ORDER BY relevance DESC, sort_key DESC, message_key DESC LIMIT ?
                 ), search_page AS MATERIALIZED (
                   SELECT message_key, sort_key, relevance FROM (
                     SELECT message_key, sort_key, relevance FROM search_max
                     WHERE (SELECT COUNT(*) FROM search_max) >= ?
                     UNION ALL
                     SELECT message_key, sort_key, relevance FROM search_fallback
                     WHERE (SELECT COUNT(*) FROM search_max) < ?
                   )
                   ORDER BY relevance DESC, sort_key DESC, message_key DESC LIMIT ?
                 ) SELECT message_key FROM search_page ORDER BY relevance DESC, sort_key DESC, message_key DESC"
            )
            .unwrap();
            return Ok(Some(Query { sql, bindings }));
        }
    }

    let mut bindings = vec![seed.1.to_owned().into(), seed.2.clone().into()];
    let mut scope = String::new();
    push_message_scope("scoped", &mut scope, &mut bindings, true, false);
    let seed_from = if scope.is_empty() {
        "message_fts f"
    } else if account_first {
        "messages scoped CROSS JOIN message_fts f ON f.message_id = scoped.id"
    } else {
        "message_fts f CROSS JOIN messages scoped ON scoped.id = f.message_id"
    };
    let seed_group_by = if account_first {
        "GROUP BY f.message_id"
    } else {
        "GROUP BY +f.message_id"
    };
    let weight = if options.sort.is_none() {
        ", MAX(CASE f.field WHEN 'subject' THEN 6 WHEN 'sender' THEN 4 ELSE 1 END) AS weight"
    } else {
        ""
    };

    let mut sql = format!(
        "WITH search_seed AS MATERIALIZED (SELECT f.message_id{weight} FROM {seed_from}
         WHERE f.term >= ? AND f.term < ?{scope} {seed_group_by})"
    );
    let mut joins = String::new();
    let mut rank = String::from("t0.weight");
    let term_uses_seed = account_first || seed.0 <= SCOPE_PROBE;
    let term_from = if term_uses_seed {
        "search_seed s CROSS JOIN message_fts f ON f.message_id = s.message_id"
    } else {
        "message_fts f"
    };
    let term_group_by = if term_uses_seed {
        "GROUP BY f.message_id"
    } else {
        "GROUP BY +f.message_id"
    };
    for (index, (_, token, upper)) in rest.iter().enumerate() {
        let number = index + 1;
        write!(
            sql,
            ", search_term_{number} AS MATERIALIZED (SELECT f.message_id{weight}
             FROM {term_from} WHERE f.term >= ? AND f.term < ? {term_group_by})"
        )
        .unwrap();
        bindings.extend([(*token).to_owned().into(), upper.clone().into()]);
        write!(
            joins,
            " CROSS JOIN search_term_{number} t{number} ON t{number}.message_id = t0.message_id"
        )
        .unwrap();
        write!(rank, " + t{number}.weight").unwrap();
    }

    let mut filters = Vec::new();
    if let Some(account) = account {
        filters.push("m.account_id = ?");
        bindings.push(account.to_owned().into());
    }
    if options.filter_to_me {
        filters.push("EXISTS (SELECT 1 FROM accounts own WHERE own.id = m.account_id AND morrow_to_me(m.to_json, own.email) = 1)");
    }
    let where_clause = if filters.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", filters.join(" AND "))
    };

    let small_candidates =
        (rest.is_empty() && seed.0 <= 200) || account_size.is_some_and(|size| size <= 200);
    let (sort_key, collation) = match options.sort.unwrap_or(SortField::Date) {
        SortField::Date => ("m.list_sort_ts", ""),
        SortField::Sender if small_candidates => (
            "COALESCE(NULLIF(m.from_display_name, ''), m.from_addr, '')",
            " COLLATE NOCASE",
        ),
        SortField::Sender => ("COALESCE(NULLIF(m.from_addr, ''), '')", " COLLATE NOCASE"),
        SortField::Subject => ("COALESCE(m.subject, '')", " COLLATE NOCASE"),
        SortField::Recipient if options.include_draft_to => (
            "COALESCE(morrow_first_draft_to(m.to_json), '')",
            " COLLATE NOCASE",
        ),
        SortField::Recipient => (
            "COALESCE(json_extract(m.to_json, '$[0]'), '')",
            " COLLATE NOCASE",
        ),
    };
    let direction = if options.sort.is_some() && options.ascending {
        "ASC"
    } else {
        "DESC"
    };
    let mut order = format!("sort_key{collation} {direction}, message_key {direction}");
    let relevance = if options.sort.is_none() {
        order.insert_str(0, "relevance DESC, ");
        format!(", ({rank}) AS relevance")
    } else {
        String::new()
    };
    bindings.push(limit.into());

    write!(
        sql,
        ", search_page AS MATERIALIZED (
           SELECT m.id AS message_key, {sort_key} AS sort_key{relevance}
           FROM search_seed t0{joins} CROSS JOIN messages m ON m.id = t0.message_id
           CROSS JOIN accounts connected ON connected.id = m.account_id{where_clause}
           ORDER BY {order} LIMIT ?
         ) SELECT message_key FROM search_page ORDER BY {order}"
    )
    .unwrap();
    Ok(Some(Query { sql, bindings }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_escaping_and_utf16_term_limits() {
        assert_eq!(
            fts5_phrase("subject:\"猫\"*"),
            Some("\"subject:\"\"猫\"\"*\"".into())
        );
        assert_eq!(fts5_phrase("a\0b"), None);
        let fits = "𠮷".repeat(40);
        let overlong = "𠮷".repeat(41);
        assert_eq!(
            inspect_terms(&format!("Ｃafé 東京タワー 한글 {fits} {overlong} CAFÉ")),
            InspectedTerms {
                tokens: vec!["cafe".into(), "東京タワー".into(), "한글".into(), fits],
                overlong: 1,
            }
        );
    }

    #[test]
    fn sender_sort_avoids_display_name_overflow_for_large_candidate_sets() {
        let small = build_query(
            &Search {
                query: "invoice",
                sort: Some(SortField::Sender),
                ascending: true,
                ..Search::default()
            },
            |_, _| Ok::<u64, ()>(12),
        )
        .unwrap()
        .unwrap();
        assert!(small.sql.contains("from_display_name"));

        let large = build_query(
            &Search {
                query: "invoice",
                sort: Some(SortField::Sender),
                ascending: true,
                ..Search::default()
            },
            |_, _| Ok::<u64, ()>(201),
        )
        .unwrap()
        .unwrap();
        assert!(!large.sql.contains("from_display_name"));
        assert!(large.sql.contains("COALESCE(NULLIF(m.from_addr, ''), '')"));
    }

    #[test]
    fn cjk_substrings_preserve_primary_terms_and_enable_non_prefix_hits() {
        let base = index_terms("香港季度財務報表摘要 invoice");
        assert_eq!(base, vec!["香港季度財務報表摘要", "invoice"]);

        let expanded = index_terms_with_cjk_substrings("香港季度財務報表摘要 invoice");
        assert!(expanded.starts_with(&base));
        assert!(expanded.iter().any(|t| t.starts_with("財務")));
        assert!(expanded.iter().any(|t| t == "摘要"));

        let huge_cjk = (0..120)
            .map(|i| format!("條款甲乙丙丁{i}財務"))
            .collect::<Vec<_>>()
            .join(" ");
        let capped = index_terms_with_cjk_substrings(&huge_cjk);
        assert!(capped.len() <= INDEX_CAP);
    }

    #[test]
    fn cjk_substrings_split_overlong_runs_and_keep_mixed_alnum_starts() {
        let overlong_cjk = format!("{}季度報告", "甲".repeat(79));
        let overlong_tokens = index_terms_with_cjk_substrings(&overlong_cjk);
        assert!(!overlong_tokens.is_empty());
        assert!(overlong_tokens.iter().any(|t| t == "季度報告"));
        assert!(overlong_tokens
            .iter()
            .all(|t| t.encode_utf16().count() <= TERM_LENGTH));
        assert!(index_terms_with_cjk_substrings(&"x".repeat(81)).is_empty());

        let mixed = index_terms_with_cjk_substrings("第2季度報告 2026年Q1財報 longenglish中文");
        assert!(mixed.iter().any(|t| t == "第2季度報告"));
        assert!(mixed.iter().any(|t| t == "2季度報告"));
        assert!(mixed.iter().any(|t| t == "q1財報"));
        assert!(mixed.iter().any(|t| t == "1財報"));
        assert!(!mixed.iter().any(|t| t == "ongenglish中文"));
    }

    #[test]
    fn prefix_upper_skips_surrogates_and_handles_char_max() {
        use rusqlite::{params_from_iter, Connection};

        assert_eq!(prefix_upper("cafe"), "caff");
        assert_eq!(prefix_upper("\u{D7FE}"), "\u{D7FF}");
        assert_eq!(prefix_upper("\u{D7FF}"), "\u{E000}");
        assert_eq!(prefix_upper("pre\u{D7FF}"), "pre\u{E000}");
        assert_eq!(prefix_upper("\u{E000}"), "\u{E001}");
        assert_eq!(prefix_upper("pre\u{E000}"), "pre\u{E001}");
        assert_eq!(prefix_upper("a\u{10FFFF}"), "b");
        assert_eq!(prefix_upper("\u{D7FF}\u{10FFFF}"), "\u{E000}");
        assert_eq!(prefix_upper("\u{10FFFD}"), "\u{10FFFE}");
        assert_eq!(prefix_upper("\u{10FFFE}"), "\u{10FFFF}");
        assert_eq!(prefix_upper("\u{10FFFF}"), "\u{10FFFF}\u{10FFFF}");

        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL,
                 date_iso TEXT NOT NULL,
                 date_source TEXT NOT NULL,
                 from_addr TEXT NOT NULL,
                 from_display_name TEXT NOT NULL,
                 subject TEXT NOT NULL
             );
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL);
             INSERT INTO accounts (id) VALUES ('acc-1');",
        )
        .unwrap();

        let fixtures = [
            ("msg-exact", "\u{D7FF}", 1_i64),
            ("msg-hit", "\u{D7FF}hit", 2),
            ("msg-max-trail", "\u{D7FF}\u{10FFFF}z", 3),
            ("msg-pua", "\u{E000}", 4),
            ("msg-pua-high", "\u{F8FF}item", 5),
            ("msg-cjk-compat", "\u{F900}compat", 6),
            ("msg-ffwc", "\u{FFFC}obj", 7),
            ("msg-fffd", "\u{FFFD}", 8),
        ];
        for (id, term, ts) in fixtures {
            db.execute(
                "INSERT INTO messages (id, account_id, list_sort_ts, date_iso, date_source, from_addr, from_display_name, subject)
                 VALUES (?, 'acc-1', ?, '2026-07-01T00:00:00Z', 'header', '', '', '')",
                (id, ts),
            )
            .unwrap();
            db.execute(
                "INSERT INTO message_fts (term, message_id, field) VALUES (?, ?, 'subject')",
                (term, id),
            )
            .unwrap();
        }

        let run_search = |token: &str| -> Vec<String> {
            let tokens = [token.to_owned()];
            let query = build_query(
                &Search {
                    tokens: Some(&tokens),
                    ..Search::default()
                },
                |sql, bindings| {
                    db.query_row(sql, params_from_iter(bindings), |row| {
                        row.get::<_, i64>(0).map(|n| n as u64)
                    })
                },
            )
            .unwrap()
            .unwrap();
            let mut stmt = db.prepare(&query.sql).unwrap();
            stmt.query_map(params_from_iter(&query.bindings), |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<String>>>()
                .unwrap()
        };

        assert_eq!(
            run_search("\u{D7FF}"),
            vec!["msg-max-trail", "msg-hit", "msg-exact"]
        );
        assert_eq!(run_search("\u{E000}"), vec!["msg-pua"]);
        assert_eq!(run_search("\u{D7FF}\u{10FFFF}"), vec!["msg-max-trail"]);
    }

    #[test]
    fn cjk_two_term_search_uses_message_fts_covering_index() {
        use rusqlite::{params_from_iter, Connection};

        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL,
                 date_iso TEXT NOT NULL,
                 date_source TEXT NOT NULL,
                 from_addr TEXT NOT NULL,
                 from_display_name TEXT NOT NULL,
                 subject TEXT NOT NULL
             );
             CREATE TABLE message_fts (
                 term TEXT NOT NULL,
                 message_id TEXT NOT NULL,
                 field TEXT NOT NULL,
                 PRIMARY KEY (term, message_id, field)
             );
             CREATE INDEX message_fts_message ON message_fts(message_id, term, field);
             INSERT INTO accounts (id) VALUES ('acc-1');",
        )
        .unwrap();

        let docs = [
            ("m-hit", "香港季度財務 報表摘要", 200_i64),
            ("m-only-1", "香港季度財務 會議記錄", 150_i64),
            ("m-only-2", "年度 報表摘要", 100_i64),
        ];
        for (id, subject, ts) in docs {
            db.execute(
                "INSERT INTO messages (id, account_id, list_sort_ts, date_iso, date_source, from_addr, from_display_name, subject)
                 VALUES (?, 'acc-1', ?, '2026-07-01T00:00:00Z', 'header', '', '', ?)",
                (id, ts, subject),
            )
            .unwrap();
            for term in index_terms_with_cjk_substrings(subject) {
                db.execute(
                    "INSERT OR IGNORE INTO message_fts (term, message_id, field) VALUES (?, ?, 'subject')",
                    (term, id),
                )
                .unwrap();
            }
        }

        let query = build_query(
            &Search {
                query: "財務 報表",
                ..Search::default()
            },
            |sql, bindings| {
                db.query_row(sql, params_from_iter(bindings), |row| {
                    row.get::<_, i64>(0).map(|n| n as u64)
                })
            },
        )
        .unwrap()
        .unwrap();

        let plan: Vec<String> = db
            .prepare(&format!("EXPLAIN QUERY PLAN {}", query.sql))
            .unwrap()
            .query_map(params_from_iter(&query.bindings), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            plan.iter()
                .any(|line| line.contains("COVERING INDEX message_fts_message")),
            "expected covering index message_fts_message in plan: {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|line| line.contains("SCAN message_fts") || line.contains("SCAN f")),
            "unexpected scan on message_fts: {plan:?}"
        );

        let hits: Vec<String> = db
            .prepare(&query.sql)
            .unwrap()
            .query_map(params_from_iter(&query.bindings), |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(hits, vec!["m-hit"]);
    }

    #[test]
    fn high_freq_prefix_search_avoids_message_fts_message_scan_and_preserves_order() {
        use rusqlite::{params_from_iter, Connection};

        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL,
                 date_iso TEXT NOT NULL,
                 date_source TEXT NOT NULL,
                 from_addr TEXT NOT NULL,
                 from_display_name TEXT NOT NULL,
                 subject TEXT NOT NULL
             );
             CREATE INDEX idx_messages_global_sort ON messages(list_sort_ts DESC, id DESC);
             CREATE INDEX idx_messages_account_folder_sort
                 ON messages(account_id, folder_path, list_sort_ts DESC, id DESC);
             CREATE TABLE message_fts (
                 term TEXT NOT NULL,
                 message_id TEXT NOT NULL,
                 field TEXT NOT NULL,
                 PRIMARY KEY (term, message_id, field)
             );
             CREATE INDEX message_fts_message ON message_fts(message_id);
             INSERT INTO accounts (id) VALUES ('acc-1');",
        )
        .unwrap();

        let total = 2_400_i64;
        let tx = db.unchecked_transaction().unwrap();
        {
            let mut ins_msg = tx
                .prepare(
                    "INSERT INTO messages (id, account_id, folder_path, list_sort_ts, date_iso, date_source, from_addr, from_display_name, subject)
                     VALUES (?1, 'acc-1', 'INBOX', ?2, '2026-07-01T00:00:00Z', 'header', '', '', '')",
                )
                .unwrap();
            let mut ins_fts = tx
                .prepare("INSERT OR IGNORE INTO message_fts (term, message_id, field) VALUES (?1, ?2, ?3)")
                .unwrap();
            for i in 0..total {
                let id = format!("m-{i:05}");
                let ts = 1_780_000_000_000_i64 + i * 1_000;
                ins_msg.execute((&id, ts)).unwrap();
                ins_fts.execute(("update", &id, "body")).unwrap();
                if i == 10 || i == 20 {
                    ins_fts.execute(("update", &id, "subject")).unwrap();
                } else if i == 30 || i == 40 {
                    ins_fts.execute(("update", &id, "sender")).unwrap();
                }
                // Extra unrelated terms so message_fts_message would be much larger than prefix range.
                ins_fts.execute(("noisealpha", &id, "body")).unwrap();
                ins_fts.execute(("noisebeta", &id, "body")).unwrap();
            }
        }
        tx.commit().unwrap();

        let explain_and_run = |search: &Search<'_>| -> (Vec<String>, Vec<String>) {
            let query = build_query(search, |sql, bindings| {
                db.query_row(sql, params_from_iter(bindings), |row| {
                    row.get::<_, i64>(0).map(|n| n as u64)
                })
            })
            .unwrap()
            .unwrap();
            let plan: Vec<String> = db
                .prepare(&format!("EXPLAIN QUERY PLAN {}", query.sql))
                .unwrap()
                .query_map(params_from_iter(&query.bindings), |row| {
                    row.get::<_, String>(3)
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let hits: Vec<String> = db
                .prepare(&query.sql)
                .unwrap()
                .query_map(params_from_iter(&query.bindings), |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            (plan, hits)
        };

        // 1. Default relevance sort on high-freq single term: subject (6) -> sender (4) -> newest body (1), no duplicates.
        let (rel_plan, rel_hits) = explain_and_run(&Search {
            query: "update",
            limit: Some(10.0),
            ..Search::default()
        });
        assert!(
            !rel_plan
                .iter()
                .any(|line| line.contains("SCAN") && line.contains("message_fts_message")),
            "unexpected SCAN message_fts_message in relevance plan: {rel_plan:?}"
        );
        assert!(
            rel_plan
                .iter()
                .any(|line| line.contains("COVERING INDEX sqlite_autoindex_message_fts_1")),
            "expected covering PK seek in relevance plan: {rel_plan:?}"
        );
        let search_lo_start = rel_plan
            .iter()
            .position(|line| line.contains("MATERIALIZE search_lo"))
            .expect("expected MATERIALIZE search_lo in relevance plan");
        let search_lo_end = rel_plan[search_lo_start + 1..]
            .iter()
            .position(|line| {
                line.starts_with("MATERIALIZE ")
                    || line == "SCAN search_lo"
                    || line == "SCAN search_page"
            })
            .map(|offset| search_lo_start + 1 + offset)
            .unwrap_or(rel_plan.len());
        let search_lo_plan = &rel_plan[search_lo_start..search_lo_end];
        assert!(
            search_lo_plan
                .iter()
                .any(|line| line.contains("idx_messages_global_sort")),
            "expected idx_messages_global_sort in search_lo plan: {search_lo_plan:?}"
        );
        assert!(
            !search_lo_plan
                .iter()
                .any(|line| line.contains("USE TEMP B-TREE FOR ORDER BY")),
            "unexpected temp B-tree order by in search_lo plan: {search_lo_plan:?}"
        );
        assert_eq!(rel_hits.len(), 10);
        assert_eq!(
            &rel_hits[..4],
            &["m-00020", "m-00010", "m-00040", "m-00030"]
        );
        assert_eq!(rel_hits[4], "m-02399");
        assert_eq!(rel_hits[9], "m-02394");

        // 2. Date sort DESC with list_sort_ts bounds: 0 SCAN message_fts_message, 0 temp B-tree, and exact range.
        // 2026-05-29T18:13:20.000Z == 1_780_078_400_000; test base is 1_780_000_000_000
        let from_iso = "2026-05-28T20:43:20.000Z"; // 1_780_001_000_000 (i = 1000)
        let before_iso = "2026-05-28T20:43:30.000Z"; // 1_780_001_010_000 (i = 1010)
        assert_eq!(parse_iso_utc_ms(from_iso), Some(1_780_001_000_000));
        assert_eq!(parse_iso_utc_ms(before_iso), Some(1_780_001_010_000));
        let (date_plan, date_hits) = explain_and_run(&Search {
            query: "update",
            sort: Some(SortField::Date),
            date_from: Some(from_iso),
            date_before: Some(before_iso),
            limit: Some(5.0),
            ..Search::default()
        });
        assert!(
            !date_plan
                .iter()
                .any(|line| line.contains("SCAN") && line.contains("message_fts_message")),
            "unexpected SCAN message_fts_message in date plan: {date_plan:?}"
        );
        assert!(
            date_plan
                .iter()
                .any(|line| line.contains("idx_messages_global_sort")),
            "expected idx_messages_global_sort in date plan: {date_plan:?}"
        );
        assert!(
            !date_plan
                .iter()
                .any(|line| line.contains("USE TEMP B-TREE FOR ORDER BY")),
            "unexpected temp B-tree order by in date plan: {date_plan:?}"
        );
        assert_eq!(
            date_hits,
            vec!["m-01009", "m-01008", "m-01007", "m-01006", "m-01005"]
        );

        // 3. Account-scoped (without folder) high-freq date sort must keep idx_messages_global_sort with 0 temp B-tree.
        let (acct_date_plan, acct_date_hits) = explain_and_run(&Search {
            query: "update",
            account: Some("acc-1"),
            sort: Some(SortField::Date),
            date_from: Some(from_iso),
            date_before: Some(before_iso),
            limit: Some(5.0),
            ..Search::default()
        });
        assert!(
            acct_date_plan
                .iter()
                .any(|line| line.contains("idx_messages_global_sort")),
            "expected idx_messages_global_sort in account-only date plan: {acct_date_plan:?}"
        );
        assert!(
            !acct_date_plan
                .iter()
                .any(|line| line.contains("USE TEMP B-TREE FOR ORDER BY")),
            "unexpected temp B-tree order by in account-only date plan: {acct_date_plan:?}"
        );
        assert_eq!(acct_date_hits, date_hits);

        // 4. Account + folder high-freq date sort uses idx_messages_account_folder_sort with 0 temp B-tree.
        let (folder_date_plan, folder_date_hits) = explain_and_run(&Search {
            query: "update",
            account: Some("acc-1"),
            folder: Some("INBOX"),
            sort: Some(SortField::Date),
            date_from: Some(from_iso),
            date_before: Some(before_iso),
            limit: Some(5.0),
            ..Search::default()
        });
        assert!(
            folder_date_plan
                .iter()
                .any(|line| line.contains("idx_messages_account_folder_sort")),
            "expected idx_messages_account_folder_sort in account+folder date plan: {folder_date_plan:?}"
        );
        assert!(
            !folder_date_plan
                .iter()
                .any(|line| line.contains("USE TEMP B-TREE FOR ORDER BY")),
            "unexpected temp B-tree order by in account+folder date plan: {folder_date_plan:?}"
        );
        assert_eq!(folder_date_hits, date_hits);
    }

    #[test]
    fn parse_iso_utc_ms_rejects_invalid_calendar_days_and_negative_time_fields() {
        // Valid leap day and boundary dates
        assert!(parse_iso_utc_ms("2024-02-29T23:59:59.999Z").is_some());
        assert!(parse_iso_utc_ms("2000-02-29T00:00:00Z").is_some());
        assert!(parse_iso_utc_ms("2026-04-30T00:00:00Z").is_some());

        // Invalid calendar days (must match SQLite julianday -> NULL)
        assert_eq!(parse_iso_utc_ms("2026-02-30T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-02-29T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("2100-02-29T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-04-31T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-06-31T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-09-31T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-11-31T00:00:00Z"), None);

        // Negative or signed time/date fields
        assert_eq!(parse_iso_utc_ms("2026-05-01T-1:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-05-01T00:-1:00Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-05-01T00:00:-1Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-05-01T+1:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-+5-01T00:00:00Z"), None);

        // Invalid timestamps must cause build_query to fall back to julianday() instead of list_sort_ts pushdown.
        for invalid in ["2026-02-30T00:00:00Z", "2026-05-01T-1:00:00Z"] {
            let query = build_query(
                &Search {
                    query: "invoice",
                    date_from: Some(invalid),
                    ..Search::default()
                },
                |_, _| Ok::<u64, ()>(1),
            )
            .unwrap()
            .unwrap();
            assert!(
                query.sql.contains("julianday("),
                "expected julianday fallback for invalid date_from={invalid}: {}",
                query.sql
            );
            assert!(
                !query.sql.contains("list_sort_ts >="),
                "unexpected list_sort_ts pushdown for invalid date_from={invalid}: {}",
                query.sql
            );
        }
    }

    #[test]
    fn w18_overlong_cjk_and_hangul_queries_chunk_and_match_indexed_mail() {
        use rusqlite::{params_from_iter, Connection};

        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL,
                 date_iso TEXT NOT NULL,
                 date_source TEXT NOT NULL,
                 from_addr TEXT NOT NULL,
                 from_display_name TEXT NOT NULL,
                 subject TEXT NOT NULL
             );
             CREATE TABLE message_fts (
                 term TEXT NOT NULL,
                 message_id TEXT NOT NULL,
                 field TEXT NOT NULL,
                 PRIMARY KEY (term, message_id, field)
             );
             CREATE INDEX message_fts_message ON message_fts(message_id, term, field);
             INSERT INTO accounts (id) VALUES ('acc-1');",
        )
        .unwrap();

        let overlong_cjk = format!("{}季度財務報告摘要", "甲".repeat(80));
        let overlong_hangul = format!("{}삼성전자분기보고서", "가".repeat(30));

        for (id, subject, ts) in [
            ("m-cjk", overlong_cjk.as_str(), 200_i64),
            ("m-hangul", overlong_hangul.as_str(), 100_i64),
        ] {
            db.execute(
                "INSERT INTO messages (id, account_id, list_sort_ts, date_iso, date_source, from_addr, from_display_name, subject)
                 VALUES (?, 'acc-1', ?, '2026-07-01T00:00:00Z', 'header', '', '', ?)",
                (id, ts, subject),
            )
            .unwrap();
            for term in index_terms_with_cjk_substrings(subject) {
                db.execute(
                    "INSERT OR IGNORE INTO message_fts (term, message_id, field) VALUES (?, ?, 'subject')",
                    (term, id),
                )
                .unwrap();
            }
        }

        let run_query = |q: &str| -> Vec<String> {
            let query = build_query(
                &Search {
                    query: q,
                    ..Search::default()
                },
                |sql, bindings| {
                    db.query_row(sql, params_from_iter(bindings), |row| {
                        row.get::<_, i64>(0).map(|n| n as u64)
                    })
                },
            )
            .unwrap()
            .expect("overlong CJK/Hangul query must not return None");
            db.prepare(&query.sql)
                .unwrap()
                .query_map(params_from_iter(&query.bindings), |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };

        assert_eq!(run_query(&overlong_cjk), vec!["m-cjk"]);
        assert_eq!(run_query(&overlong_hangul), vec!["m-hangul"]);

        // Overlong pure-ASCII queries still return None (parity with inspect_terms).
        let overlong_ascii = "x".repeat(81);
        assert!(build_query(
            &Search {
                query: &overlong_ascii,
                ..Search::default()
            },
            |_, _| Ok::<u64, ()>(1),
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn w18_hangul_choseong_and_hkscs_ext_substrings_stay_syllable_safe() {
        let hangul_terms = index_terms_with_cjk_substrings("삼성전자분기보고서");
        let expected_quarter = fold_text("분기보고서");
        let expected_elec = fold_text("전자");
        assert!(
            hangul_terms.iter().any(|t| t == &expected_quarter),
            "expected Hangul syllable-boundary suffix {expected_quarter:?} in {hangul_terms:?}"
        );
        assert!(
            hangul_terms.iter().any(|t| t.starts_with(expected_elec.as_ref())),
            "expected Hangul suffix starting with {expected_elec:?} in {hangul_terms:?}"
        );
        // No token may start on a Jungseong/Jongseong continuation jamo.
        assert!(
            hangul_terms.iter().all(|t| {
                t.chars()
                    .next()
                    .is_some_and(|ch| !matches!(ch, '\u{1160}'..='\u{11FF}' | '\u{D7B0}'..='\u{D7FB}'))
            }),
            "found token starting with Hangul continuation jamo: {hangul_terms:?}"
        );

        // Overlong Hangul word (>80 UTF-16 Jamo units) chunks cleanly at syllable boundaries.
        let overlong_hangul = "한글".repeat(25);
        let chunks = index_terms_with_cjk_substrings(&overlong_hangul);
        assert!(!chunks.is_empty());
        assert!(chunks.iter().all(|t| t.encode_utf16().count() <= TERM_LENGTH));
        assert!(chunks.iter().all(|t| {
            t.chars()
                .next()
                .is_some_and(|ch| !matches!(ch, '\u{1160}'..='\u{11FF}' | '\u{D7B0}'..='\u{D7FB}'))
        }));

        // Cantonese HKSCS / CJK Ext G (U+30000), Bopomofo (U+3105), Katakana Phonetic Ext (U+31F0).
        let ext_terms = index_terms_with_cjk_substrings("測試\u{30000}報告 ㄅㄆㄇ ㇰㇱ");
        assert!(ext_terms.iter().any(|t| t == "\u{30000}報告"));
        assert!(ext_terms.iter().any(|t| t == "ㄆㄇ"));
        assert!(ext_terms.iter().any(|t| t == "ㇱ"));
    }

    #[test]
    fn w18_parse_iso_utc_ms_supports_rfc3339_offsets_and_pushes_down_list_sort_ts() {
        let base_utc = 1_780_001_000_000_i64; // 2026-05-28T20:43:20.000Z
        assert_eq!(parse_iso_utc_ms("2026-05-29T04:43:20+08:00"), Some(base_utc));
        assert_eq!(parse_iso_utc_ms("2026-05-29T04:43:20+0800"), Some(base_utc));
        assert_eq!(parse_iso_utc_ms("2026-05-28T15:43:20.250-05:00"), Some(base_utc + 250));
        assert_eq!(parse_iso_utc_ms("2026-05-28T15:43:20-0500"), Some(base_utc));
        assert_eq!(parse_iso_utc_ms("2026-05-28T20:43:20+00:00"), Some(base_utc));
        assert_eq!(parse_iso_utc_ms("2026-05-28T20:43:20+0000"), Some(base_utc));

        // Reject unknown local (-00:00 / -0000), out-of-range offsets, and signed time fields.
        for invalid in [
            "2026-05-28T20:43:20-00:00",
            "2026-05-28T20:43:20-0000",
            "2026-05-28T20:43:20+24:00",
            "2026-05-28T20:43:20+08:60",
            "2026-05-28T20:43:20+8:00",
            "2026-05-28T-1:00:00+08:00",
            "2026-05-28T+1:00:00+08:00",
            "2026-05-28T20:43:20",
            "2026-05-28T20:43:20+漢a",
            "2026-05-28T20:43:20+漢:a",
        ] {
            assert_eq!(parse_iso_utc_ms(invalid), None, "expected None for {invalid}");
        }

        // build_query pushes RFC 3339 offset bounds onto list_sort_ts instead of julianday().
        let query = build_query(
            &Search {
                query: "invoice",
                date_from: Some("2026-05-29T04:43:20+08:00"),
                date_before: Some("2026-05-29T04:43:30+08:00"),
                ..Search::default()
            },
            |sql, _| {
                if sql.contains("SELECT EXISTS") {
                    Ok::<u64, ()>(0)
                } else {
                    Ok::<u64, ()>(1)
                }
            },
        )
        .unwrap()
        .unwrap();
        assert!(
            query.sql.contains("list_sort_ts >= ?") && query.sql.contains("list_sort_ts < ?"),
            "expected list_sort_ts pushdown for RFC 3339 offset: {}",
            query.sql
        );
        assert!(
            !query.sql.contains("julianday("),
            "unexpected julianday fallback for RFC 3339 offset: {}",
            query.sql
        );
    }

    #[test]
    fn p3_w2a_2_scan_postings_top_k_cancels_at_256_stride_and_pre_cancelled() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        // 1. Pre-cancelled token aborts before scanning a single posting.
        let pre_called = AtomicUsize::new(0);
        let pre_res = scan_postings_top_k(
            TopKOptions::new(10),
            || true,
            || -> Result<Option<PostingEntry>, ()> {
                pre_called.fetch_add(1, Ordering::Relaxed);
                Ok(Some(PostingEntry {
                    message_id: "m-0".into(),
                    relevance: 6,
                    sort_ts: 1000,
                    max_remaining_relevance: None,
                    max_remaining_sort_ts: None,
                }))
            },
        );
        assert_eq!(pre_res, Err(SearchExecutionError::Cancelled));
        assert_eq!(pre_called.load(Ordering::Relaxed), 0);

        // 2. Cancelling after posting #300 stops at the next 256-entry boundary (512),
        // never scanning the remaining 10,000 postings.
        let cancelled = AtomicBool::new(false);
        let produced = AtomicUsize::new(0);
        let mid_res = scan_postings_top_k(
            TopKOptions::new(20),
            || cancelled.load(Ordering::Acquire),
            || -> Result<Option<PostingEntry>, ()> {
                let idx = produced.fetch_add(1, Ordering::Relaxed);
                if idx >= 10_000 {
                    return Ok(None);
                }
                if idx == 300 {
                    cancelled.store(true, Ordering::Release);
                }
                Ok(Some(PostingEntry {
                    message_id: format!("m-{idx:05}"),
                    relevance: 1,
                    sort_ts: 10_000 - idx as i64,
                    max_remaining_relevance: None,
                    max_remaining_sort_ts: None,
                }))
            },
        );
        assert_eq!(mid_res, Err(SearchExecutionError::Cancelled));
        assert_eq!(
            produced.load(Ordering::Relaxed),
            CANCEL_CHECK_STRIDE * 2,
            "must check cancel flag every 256 postings and stop at 512"
        );
    }

    #[test]
    fn p3_w2a_2_scan_postings_top_k_early_terminates_preserving_exact_relevance_and_order() {
        use rusqlite::Connection;

        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 list_sort_ts INTEGER NOT NULL
             );
             CREATE TABLE message_fts (
                 term TEXT NOT NULL,
                 message_id TEXT NOT NULL,
                 field TEXT NOT NULL,
                 PRIMARY KEY (term, message_id, field)
             );",
        )
        .unwrap();

        // Seed 3,000 postings across subject (6), sender (4), and body (1), including duplicates.
        let tx = db.unchecked_transaction().unwrap();
        {
            let mut ins_m = tx
                .prepare("INSERT INTO messages (id, list_sort_ts) VALUES (?1, ?2)")
                .unwrap();
            let mut ins_f = tx
                .prepare("INSERT INTO message_fts (term, message_id, field) VALUES ('invoice', ?1, ?2)")
                .unwrap();
            for i in 0..3_000_i64 {
                let id = format!("m-{i:04}");
                let ts = 1_700_000_000_000_i64 + i * 1_000;
                ins_m.execute((&id, ts)).unwrap();
                ins_f.execute((&id, "body")).unwrap();
                if i % 400 == 0 {
                    // 8 subject hits: m-0000, m-0400, ..., m-2800
                    ins_f.execute((&id, "subject")).unwrap();
                }
                if i % 300 == 50 {
                    // 10 sender hits: m-0050, m-0350, ..., m-2750
                    ins_f.execute((&id, "sender")).unwrap();
                }
            }
        }
        tx.commit().unwrap();

        // Ground truth via full SQL relevance + sort_ts DESC ordering.
        let expected_top_12: Vec<String> = db
            .prepare(
                "SELECT f.message_id
                 FROM message_fts f
                 JOIN messages m ON m.id = f.message_id
                 WHERE f.term = 'invoice'
                 GROUP BY f.message_id
                 ORDER BY MAX(CASE f.field WHEN 'subject' THEN 6 WHEN 'sender' THEN 4 ELSE 1 END) DESC,
                          m.list_sort_ts DESC,
                          f.message_id DESC
                 LIMIT 12",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();

        // Stream postings tier-by-tier: subject (6) -> sender (4) -> body (1).
        struct TierRows {
            rel: u32,
            rem_after: u32,
            rows: Vec<(String, i64)>,
        }
        let mut tiers: Vec<TierRows> = Vec::new();
        for (field, rem_after) in [("subject", 4_u32), ("sender", 1_u32), ("body", 0_u32)] {
            let rel = field_relevance_weight(field);
            let rows: Vec<(String, i64)> = db
                .prepare(
                    "SELECT f.message_id, m.list_sort_ts
                     FROM message_fts f
                     JOIN messages m ON m.id = f.message_id
                     WHERE f.term = 'invoice' AND f.field = ?1
                     ORDER BY m.list_sort_ts DESC, f.message_id DESC",
                )
                .unwrap()
                .query_map([field], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            tiers.push(TierRows {
                rel,
                rem_after,
                rows,
            });
        }

        let mut flat: Vec<PostingEntry> = Vec::new();
        for TierRows {
            rel,
            rem_after,
            rows,
        } in tiers
        {
            let len = rows.len();
            for (idx, (id, ts)) in rows.into_iter().enumerate() {
                let is_last_in_tier = idx + 1 == len;
                flat.push(PostingEntry {
                    message_id: id,
                    relevance: rel,
                    sort_ts: ts,
                    max_remaining_relevance: Some(if is_last_in_tier { rem_after } else { rel }),
                    max_remaining_sort_ts: if is_last_in_tier { None } else { Some(ts) },
                });
            }
        }
        let total_postings = flat.len();
        let mut iter = flat.into_iter();

        let outcome = scan_postings_top_k(TopKOptions::new(12), || false, || -> Result<_, ()> {
            Ok(iter.next())
        })
        .unwrap();

        assert_eq!(outcome.message_ids, expected_top_12);
        assert!(outcome.early_terminated, "must early terminate before scanning 3,000 body postings");
        assert!(
            outcome.scanned < 30,
            "expected <30 scanned postings out of {total_postings}, got {}",
            outcome.scanned
        );
    }

    #[test]
    fn p3_w2a_2_build_query_cancellable_aborts_before_exhausting_probes() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let cancelled = AtomicBool::new(false);
        let probes = AtomicUsize::new(0);
        let res = build_query_cancellable(
            &Search {
                query: "alpha beta gamma delta",
                account: Some("acct-1"),
                ..Search::default()
            },
            || cancelled.load(Ordering::Acquire),
            |_sql, _bindings| -> Result<u64, ()> {
                let n = probes.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 2 {
                    cancelled.store(true, Ordering::Release);
                }
                Ok(10)
            },
        );
        assert_eq!(res.err(), Some(SearchExecutionError::Cancelled));
        assert_eq!(probes.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn p3_w2a_2_scan_postings_top_k_does_not_early_stop_when_max_remaining_relevance_is_none() {
        // Postings arrive with decreasing sort_ts and max_remaining_relevance: None.
        // A later posting has higher relevance (subject = 6) and must not be missed.
        let postings = vec![
            PostingEntry {
                message_id: "body-new".to_owned(),
                relevance: 1,
                sort_ts: 300,
                max_remaining_relevance: None,
                max_remaining_sort_ts: Some(200),
            },
            PostingEntry {
                message_id: "body-mid".to_owned(),
                relevance: 1,
                sort_ts: 200,
                max_remaining_relevance: None,
                max_remaining_sort_ts: Some(100),
            },
            PostingEntry {
                message_id: "subject-old".to_owned(),
                relevance: 6,
                sort_ts: 100,
                max_remaining_relevance: None,
                max_remaining_sort_ts: Some(50),
            },
        ];
        let total = postings.len();
        let mut iter = postings.into_iter();
        let outcome = scan_postings_top_k(TopKOptions::new(2), || false, || -> Result<_, ()> {
            Ok(iter.next())
        })
        .unwrap();

        assert!(!outcome.early_terminated);
        assert_eq!(outcome.scanned, total);
        assert_eq!(
            outcome.message_ids,
            vec!["subject-old".to_owned(), "body-new".to_owned()]
        );
    }

    #[test]
    fn p3_w2a_2_scan_postings_top_k_ascending_early_terminates_and_preserves_order() {
        // Ascending sort_ts: smaller timestamps rank higher within the same relevance tier.
        let postings = vec![
            PostingEntry {
                message_id: "s-100".to_owned(),
                relevance: 6,
                sort_ts: 100,
                max_remaining_relevance: Some(6),
                max_remaining_sort_ts: Some(200),
            },
            PostingEntry {
                message_id: "s-200".to_owned(),
                relevance: 6,
                sort_ts: 200,
                max_remaining_relevance: Some(6),
                max_remaining_sort_ts: Some(300),
            },
            // Should never be scanned because rem_rel == 6 and rem_ts (300) > worst.sort_ts (200).
            PostingEntry {
                message_id: "s-300".to_owned(),
                relevance: 6,
                sort_ts: 300,
                max_remaining_relevance: Some(1),
                max_remaining_sort_ts: Some(400),
            },
            PostingEntry {
                message_id: "b-050".to_owned(),
                relevance: 1,
                sort_ts: 50,
                max_remaining_relevance: Some(0),
                max_remaining_sort_ts: None,
            },
        ];
        let mut iter = postings.into_iter();
        let outcome = scan_postings_top_k(
            TopKOptions {
                ascending: true,
                ..TopKOptions::new(2)
            },
            || false,
            || -> Result<_, ()> { Ok(iter.next()) },
        )
        .unwrap();

        assert!(outcome.early_terminated);
        assert_eq!(outcome.scanned, 2);
        assert_eq!(
            outcome.message_ids,
            vec!["s-100".to_owned(), "s-200".to_owned()]
        );

        // With ascending: true and max_remaining_relevance: None, must NOT early stop before a later higher-relevance hit.
        let postings_none = vec![
            PostingEntry {
                message_id: "b-100".to_owned(),
                relevance: 1,
                sort_ts: 100,
                max_remaining_relevance: None,
                max_remaining_sort_ts: Some(200),
            },
            PostingEntry {
                message_id: "b-200".to_owned(),
                relevance: 1,
                sort_ts: 200,
                max_remaining_relevance: None,
                max_remaining_sort_ts: Some(300),
            },
            PostingEntry {
                message_id: "s-500".to_owned(),
                relevance: 6,
                sort_ts: 500,
                max_remaining_relevance: None,
                max_remaining_sort_ts: Some(600),
            },
        ];
        let mut iter_none = postings_none.into_iter();
        let outcome_none = scan_postings_top_k(
            TopKOptions {
                ascending: true,
                ..TopKOptions::new(2)
            },
            || false,
            || -> Result<_, ()> { Ok(iter_none.next()) },
        )
        .unwrap();

        assert!(!outcome_none.early_terminated);
        assert_eq!(outcome_none.scanned, 3);
        assert_eq!(
            outcome_none.message_ids,
            vec!["s-500".to_owned(), "b-100".to_owned()]
        );
    }

    #[test]
    fn perf4_fold_text_ascii_fast_path_borrows_lowercase_and_matches_unicode() {
        assert!(matches!(
            fold_text("invoice-2026 alpha"),
            Cow::Borrowed("invoice-2026 alpha")
        ));
        assert_eq!(
            fold_text("Quarterly INVOICE #42").as_ref(),
            "quarterly invoice #42"
        );
        assert_eq!(
            fold_text("Ｃafé 東京タワー e\u{0301} İ").as_ref(),
            "cafe 東京タワー e i"
        );
        assert_eq!(
            inspect_terms("Quarterly INVOICE #42").tokens,
            vec!["quarterly", "invoice", "42"]
        );
    }

    #[test]
    fn perf4_scan_postings_top_k_100k_deterministic_tie_breaking_and_promotions() {
        let total = 100_000usize;
        let k = 50usize;

        for ascending in [false, true] {
            let mut expected_best: HashMap<String, (u32, i64)> = HashMap::new();
            let mut entries = Vec::with_capacity(total);
            for i in 0..total {
                // Deliberately include duplicate message IDs with both promotions and demotions,
                // tied relevance, and tied sort_ts so deterministic message_id tie-breaking is exercised.
                let msg_num = if i % 7 == 0 { i / 7 } else { i };
                let id = format!("m-{msg_num:06}");
                let rel = match i % 23 {
                    0 => 6,
                    1 | 2 => 4,
                    _ => 1,
                };
                let ts = ((i * 7919) % 10_000) as i64;
                expected_best
                    .entry(id.clone())
                    .and_modify(|prev| {
                        if cmp_score_same_id(rel, ts, prev.0, prev.1, ascending)
                            == Ordering::Greater
                        {
                            *prev = (rel, ts);
                        }
                    })
                    .or_insert((rel, ts));
                entries.push(PostingEntry {
                    message_id: id,
                    relevance: rel,
                    sort_ts: ts,
                    max_remaining_relevance: None,
                    max_remaining_sort_ts: None,
                });
            }

            let mut expected: Vec<(u32, i64, String)> = expected_best
                .into_iter()
                .map(|(id, (rel, ts))| (rel, ts, id))
                .collect();
            expected.sort_by(|a, b| {
                cmp_quality_parts(b.0, b.1, &b.2, a.0, a.1, &a.2, ascending)
            });
            expected.truncate(k);
            let expected_ids: Vec<String> = expected.into_iter().map(|(_, _, id)| id).collect();

            let mut iter = entries.into_iter();
            let outcome = scan_postings_top_k(
                TopKOptions {
                    limit: k,
                    ascending,
                    check_stride: CANCEL_CHECK_STRIDE,
                },
                || false,
                || -> Result<_, ()> { Ok(iter.next()) },
            )
            .unwrap();
            assert_eq!(outcome.scanned, total);
            assert!(!outcome.early_terminated);
            assert_eq!(outcome.message_ids, expected_ids);
        }
    }

    #[test]
    #[ignore = "100k Top-K and fold_text microbenchmark (run with --release -- --ignored --nocapture)"]
    fn perf4_bench_100k_topk_and_fold_text_ascii() {
        use std::time::Instant;

        // 1. 100k scan_postings_top_k microbenchmark
        let total = 100_000usize;
        let k = 100usize;
        let template: Vec<PostingEntry> = (0..total)
            .map(|i| PostingEntry {
                message_id: format!("fixture-msg-{i:06}"),
                relevance: match i % 50 {
                    0 => 6,
                    1..=3 => 4,
                    _ => 1,
                },
                sort_ts: ((i * 7919) % 50_000) as i64,
                max_remaining_relevance: None,
                max_remaining_sort_ts: None,
            })
            .collect();

        // Baseline (legacy) algorithm that inserts into best_by_id & clones before checking heap worst
        let legacy_scan = |entries: Vec<PostingEntry>| -> Vec<String> {
            let mut best_by_id: HashMap<String, (u32, i64)> = HashMap::with_capacity(k);
            let mut heap: BinaryHeap<Reverse<RankedCandidate>> = BinaryHeap::with_capacity(k + 1);
            for entry in entries {
                let candidate = RankedCandidate {
                    relevance: entry.relevance,
                    sort_ts: entry.sort_ts,
                    message_id: entry.message_id,
                    ascending: false,
                };
                let should_update = match best_by_id.get(&candidate.message_id) {
                    Some(&(prev_rel, prev_ts)) => {
                        let prev = RankedCandidate {
                            relevance: prev_rel,
                            sort_ts: prev_ts,
                            message_id: candidate.message_id.clone(),
                            ascending: false,
                        };
                        candidate.cmp_quality(&prev) == Ordering::Greater
                    }
                    None => true,
                };
                if should_update {
                    if best_by_id.len() < k || best_by_id.contains_key(&candidate.message_id) {
                        best_by_id.insert(
                            candidate.message_id.clone(),
                            (candidate.relevance, candidate.sort_ts),
                        );
                        heap.push(Reverse(candidate));
                    } else {
                        while let Some(Reverse(top)) = heap.peek() {
                            match best_by_id.get(&top.message_id) {
                                Some(&(rel, ts)) if rel == top.relevance && ts == top.sort_ts => break,
                                _ => {
                                    heap.pop();
                                }
                            }
                        }
                        if heap
                            .peek()
                            .is_none_or(|Reverse(worst)| candidate.cmp_quality(worst) == Ordering::Greater)
                        {
                            if let Some(Reverse(evicted)) = heap.pop() {
                                best_by_id.remove(&evicted.message_id);
                            }
                            best_by_id.insert(
                                candidate.message_id.clone(),
                                (candidate.relevance, candidate.sort_ts),
                            );
                            heap.push(Reverse(candidate));
                        }
                    }
                }
            }
            let mut ranked: Vec<RankedCandidate> = best_by_id
                .into_iter()
                .map(|(message_id, (relevance, sort_ts))| RankedCandidate {
                    relevance,
                    sort_ts,
                    message_id,
                    ascending: false,
                })
                .collect();
            ranked.sort_by(|a, b| b.cmp_quality(a));
            ranked.truncate(k);
            ranked.into_iter().map(|c| c.message_id).collect()
        };

        let rounds = 5;
        let mut topk_before = Vec::with_capacity(rounds);
        let mut topk_after = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let e1 = template.clone();
            let t0 = Instant::now();
            let legacy_ids = legacy_scan(e1);
            topk_before.push(t0.elapsed().as_secs_f64() * 1000.0);

            let mut iter = template.clone().into_iter();
            let t1 = Instant::now();
            let fast = scan_postings_top_k(
                TopKOptions::new(k),
                || false,
                || -> Result<_, ()> { Ok(iter.next()) },
            )
            .unwrap();
            topk_after.push(t1.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(fast.message_ids, legacy_ids);
        }
        topk_before.sort_by(f64::total_cmp);
        topk_after.sort_by(f64::total_cmp);
        eprintln!(
            "PERF4_100K_TOPK before_median_ms={:.3} after_median_ms={:.3} speedup={:.2}x reduction_pct={:.1}%",
            topk_before[rounds / 2],
            topk_after[rounds / 2],
            topk_before[rounds / 2] / topk_after[rounds / 2].max(1e-6),
            (1.0 - topk_after[rounds / 2] / topk_before[rounds / 2]) * 100.0
        );

        // 2. 100k fold_text ASCII microbenchmark (legacy Unicode pipeline vs ASCII fast-path)
        let samples: Vec<String> = (0..100_000usize)
            .map(|i| {
                if i % 2 == 0 {
                    format!("invoice-2026-q4-report-{i} billing@vendor.example")
                } else {
                    format!("Quarterly Invoice #{i} from Finance Team <billing@vendor.example>")
                }
            })
            .collect();
        let legacy_fold = |text: &str| -> String {
            let normalized: String = text.nfkc().collect();
            CaseMapper::new()
                .lowercase_to_string(&normalized, &langid!("und"))
                .nfd()
                .filter(|&ch| !unicode_normalization::char::is_combining_mark(ch))
                .collect()
        };
        let t0 = Instant::now();
        let mut legacy_bytes = 0usize;
        for s in &samples {
            legacy_bytes += legacy_fold(s).len();
        }
        let fold_before_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let mut fast_bytes = 0usize;
        for s in &samples {
            fast_bytes += fold_text(s).len();
        }
        let fold_after_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(legacy_bytes, fast_bytes);
        eprintln!(
            "PERF4_100K_FOLD_ASCII before_ms={fold_before_ms:.2} after_ms={fold_after_ms:.2} speedup={:.1}x reduction_pct={:.1}%",
            fold_before_ms / fold_after_ms.max(1e-6),
            (1.0 - fold_after_ms / fold_before_ms) * 100.0
        );
    }
}
