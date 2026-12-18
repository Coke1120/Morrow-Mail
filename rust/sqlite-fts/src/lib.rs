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
use std::{collections::HashSet, fmt::Write};
use unicode_normalization::UnicodeNormalization;

const INDEX_CAP: usize = 4000;
const QUERY_CAP: usize = 16;
const TERM_LENGTH: usize = 80;
const SCOPE_PROBE: u64 = 2048;
const ACCOUNT_PROBE: u64 = 8192;
const ACCOUNT_TERM_PROBE: u64 = 65536;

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
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{2FA1F}'
    )
}

fn fold_text(text: &str) -> String {
    let normalized: String = text.nfkc().collect();
    CaseMapper::new()
        .lowercase_to_string(&normalized, &langid!("und"))
        .nfd()
        .filter(|&ch| !unicode_normalization::char::is_combining_mark(ch))
        .collect()
}

fn word_runs(folded: &str) -> impl Iterator<Item = &str> {
    let categories = maps::general_category();
    const WORD: GeneralCategoryGroup =
        GeneralCategoryGroup::Letter.union(GeneralCategoryGroup::Number);
    folded
        .split(move |ch| !WORD.contains(categories.get(ch)))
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

fn is_cjk_suffix_start(prev: char, ch: char) -> bool {
    is_cjk_char(ch) || is_cjk_char(prev) || prev.is_numeric() != ch.is_numeric()
}

/// Terms to insert into `message_fts` when indexing live mail, preserving all
/// primary `index_terms` tokens (splitting overlong CJK runs into bounded chunks)
/// and adding CJK / mixed-token suffix tokens within `INDEX_CAP` and `TERM_LENGTH`.
pub fn index_terms_with_cjk_substrings(text: &str) -> Vec<String> {
    let folded = fold_text(text);
    let mut tokens = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut cjk_words: Vec<&str> = Vec::new();

    for word in word_runs(&folded) {
        if tokens.len() >= INDEX_CAP {
            break;
        }
        let has_cjk = word.chars().any(is_cjk_char);
        if word.encode_utf16().count() <= TERM_LENGTH {
            if seen.insert(word) {
                tokens.push(word.to_owned());
                if has_cjk {
                    cjk_words.push(word);
                }
            }
        } else if has_cjk {
            let mut rest = word;
            while !rest.is_empty() && tokens.len() < INDEX_CAP {
                let chunk = clip_utf16(rest, TERM_LENGTH);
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
            let suffix = clip_utf16(&word[byte_idx..], TERM_LENGTH);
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

fn inspect(text: &str, cap: usize) -> InspectedTerms {
    let folded = fold_text(text);
    let mut inspected = InspectedTerms::default();
    let mut seen = HashSet::new();
    for term in word_runs(&folded) {
        if term.encode_utf16().count() > TERM_LENGTH {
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
            extracted = inspect(options.query, QUERY_CAP).tokens;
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

    let mut bindings = vec![seed.1.to_owned().into(), seed.2.clone().into()];
    let mut scope = String::new();
    for (value, clause) in [
        (account, " AND scoped.account_id = ?"),
        (folder, " AND scoped.folder_path = ?"),
    ] {
        if let Some(value) = value {
            scope.push_str(clause);
            bindings.push(value.to_owned().into());
        }
    }
    if options.date_from.is_some() || options.date_before.is_some() {
        scope.push_str(" AND scoped.date_source IS NOT 'unknown'");
        for (value, clause) in [
            (
                options.date_from,
                " AND julianday(scoped.date_iso) >= julianday(?)",
            ),
            (
                options.date_before,
                " AND julianday(scoped.date_iso) < julianday(?)",
            ),
        ] {
            if let Some(value) = value {
                scope.push_str(clause);
                bindings.push(value.to_owned().into());
            }
        }
    }
    let seed_from = if scope.is_empty() {
        "message_fts f"
    } else if account_first {
        "messages scoped CROSS JOIN message_fts f ON f.message_id = scoped.id"
    } else {
        "message_fts f CROSS JOIN messages scoped ON scoped.id = f.message_id"
    };
    let weight = if options.sort.is_none() {
        ", MAX(CASE f.field WHEN 'subject' THEN 6 WHEN 'sender' THEN 4 ELSE 1 END) AS weight"
    } else {
        ""
    };

    let mut sql = format!(
        "WITH search_seed AS MATERIALIZED (SELECT f.message_id{weight} FROM {seed_from}
         WHERE f.term >= ? AND f.term < ?{scope} GROUP BY f.message_id)"
    );
    let mut joins = String::new();
    let mut rank = String::from("t0.weight");
    let term_from = if account_first || seed.0 <= SCOPE_PROBE {
        "search_seed s CROSS JOIN message_fts f ON f.message_id = s.message_id"
    } else {
        "message_fts f"
    };
    for (index, (_, token, upper)) in rest.iter().enumerate() {
        let number = index + 1;
        write!(
            sql,
            ", search_term_{number} AS MATERIALIZED (SELECT f.message_id{weight}
             FROM {term_from} WHERE f.term >= ? AND f.term < ? GROUP BY f.message_id)"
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
    let limit = if options.timeline {
        1001
    } else {
        options
            .limit
            .filter(|n| n.is_finite())
            .unwrap_or(100.0)
            .clamp(1.0, 100.0) as i64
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
}
