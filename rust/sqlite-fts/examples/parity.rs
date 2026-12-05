#![forbid(unsafe_code)]

use morrow_sqlite_fts::{
    build_query, fts5_phrase, index_terms, inspect_terms, Command, Search, SortField, Storage,
    Value,
};
use rusqlite::{params_from_iter, Connection, OpenFlags};
use serde::Deserialize;
use serde_json::{json, Value as Json};
use std::{env, io, path::Path, time::Instant};

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Case {
    query: String,
    tokens: Option<Vec<String>>,
    account_id: Option<String>,
    account_required: bool,
    folder_id: Option<String>,
    date_from: Option<String>,
    date_before: Option<String>,
    filter_to_me: bool,
    sort_by: Option<String>,
    sort_direction: Option<String>,
    include_draft_to: bool,
    timeline: bool,
    limit: Option<f64>,
}

#[derive(Deserialize)]
struct Fixture {
    searches: Vec<Case>,
    terms: Vec<String>,
    phrases: Vec<String>,
    documents: Vec<String>,
    index_sample: String,
}

fn search(db: &Connection, case: &Case) -> rusqlite::Result<Json> {
    let sort = case
        .sort_by
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(|field| match field {
            "sender" => SortField::Sender,
            "recipient" => SortField::Recipient,
            "subject" => SortField::Subject,
            _ => SortField::Date,
        });
    let options = Search {
        query: &case.query,
        tokens: case.tokens.as_deref(),
        account: case.account_id.as_deref(),
        account_required: case.account_required,
        folder: case.folder_id.as_deref(),
        date_from: case.date_from.as_deref(),
        date_before: case.date_before.as_deref(),
        filter_to_me: case.filter_to_me,
        sort,
        ascending: case.sort_direction.as_deref() == Some("asc"),
        include_draft_to: case.include_draft_to,
        timeline: case.timeline,
        limit: case.limit,
    };
    let count = |sql: &str, bindings: &[Value]| {
        db.query_row(sql, params_from_iter(bindings), |row| {
            row.get::<_, i64>(0).map(|count| count as u64)
        })
    };
    let Some(query) = build_query(&options, count)? else {
        return Ok(json!([]));
    };

    // Execute these plans in Node with the actual host functions.
    if case.filter_to_me || (case.sort_by.as_deref() == Some("recipient") && case.include_draft_to)
    {
        let bindings: Vec<_> = query
            .bindings
            .iter()
            .map(|value| match value {
                Value::Text(text) => json!(text),
                Value::Integer(number) => json!(number),
                _ => unreachable!("unexpected search parameter type"),
            })
            .collect();
        return Ok(json!({ "sql": query.sql, "bindings": bindings }));
    }

    let mut stmt = db.prepare(&query.sql)?;
    let ids = stmt
        .query_map(params_from_iter(&query.bindings), |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!(ids))
}

fn phrases(fixture: &Fixture) -> rusqlite::Result<Vec<Json>> {
    let db = Connection::open_in_memory()?;
    db.execute("CREATE VIRTUAL TABLE docs USING fts5(body)", [])?;
    for document in &fixture.documents {
        db.execute("INSERT INTO docs(body) VALUES (?)", [document])?;
    }
    let mut stmt = db.prepare("SELECT rowid FROM docs WHERE docs MATCH ? ORDER BY rowid")?;
    fixture
        .phrases
        .iter()
        .map(|text| {
            let Some(phrase) = fts5_phrase(text) else {
                return Ok(Json::Null);
            };
            let ids = stmt
                .query_map([&phrase], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(json!({ "phrase": phrase, "ids": ids }))
        })
        .collect()
}

fn main() -> morrow_mail_storage::Result<()> {
    let args: Vec<_> = env::args_os().collect();
    let file = Path::new(&args[2]);
    match args[1].to_str() {
        Some("search") => {
            let fixture: Fixture = serde_json::from_reader(io::stdin().lock())?;
            let db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let snapshot = db.unchecked_transaction()?;
            let mut milliseconds = 0.0;
            let mut results = Vec::new();
            for case in &fixture.searches {
                let began = Instant::now();
                let result = search(&snapshot, case)?;
                if result.is_array() {
                    milliseconds += began.elapsed().as_secs_f64() * 1000.0;
                }
                results.push(result);
            }
            let terms: Vec<_> = fixture
                .terms
                .iter()
                .map(|text| {
                    let inspected = inspect_terms(text);
                    json!({ "tokens": inspected.tokens, "overlong": inspected.overlong })
                })
                .collect();
            println!(
                "{}",
                json!({ "results": results, "terms": terms, "fts": phrases(&fixture)?, "milliseconds": milliseconds, "index": index_terms(&fixture.index_sample) })
            );
        }
        Some("replay" | "rollback") => {
            let mut store = Storage::open(file)?;
            if args[1] == "rollback" {
                let sequence = store.sequence();
                let attempt = store.transact(&[Command {
                    sql: "INSERT INTO fixture VALUES (?)".to_owned(),
                    bindings: vec![vec![3.into()], vec![1.into()]],
                }]);
                assert!(attempt.is_err());
                assert_eq!(store.sequence(), sequence);
            }
            let rows = store.query_row(
                "SELECT json_group_array(id) FROM (SELECT id FROM fixture ORDER BY id)",
                [],
                |row| row.get::<_, String>(0),
            )?;
            println!(
                "{}",
                json!({ "sequence": store.sequence(), "rows": serde_json::from_str::<Json>(&rows)? })
            );
        }
        _ => panic!("expected search, replay or rollback"),
    }
    Ok(())
}
