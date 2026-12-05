use crate::js_space;
use icu_collator::Collator;
use icu_locale_core::Locale;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

const EXTRA_SIGHTING_MS: f64 = 604_800_000.0;
const LIMIT: usize = 8;

#[derive(Clone, Deserialize, Serialize)]
pub struct Person {
    /// Normalized email from the compose address parser.
    pub email: String,
    pub name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pub account_id: String,
    pub id: String,
    pub gmail_id: Option<String>,
    pub seen_at: f64,
    pub draft: bool,
    pub people: Vec<Person>,
}

#[derive(Default)]
struct Rank {
    last_seen: f64,
    count: usize,
}

impl Rank {
    fn score(&self) -> f64 {
        self.last_seen + (self.count - 1) as f64 * EXTRA_SIGHTING_MS
    }
}

fn needle(query: &str) -> Vec<u16> {
    let mut prefix: Vec<_> = query.encode_utf16().take(200).collect();
    let trailing = prefix
        .last()
        .copied()
        .filter(|unit| (0xd800..=0xdbff).contains(unit));
    if trailing.is_some() {
        // Preserve the split surrogate through JS's trim and lowercase steps.
        if let Some(last) = prefix.last_mut() {
            *last = 0xfffd;
        }
    }
    let text = String::from_utf16_lossy(&prefix);
    let text = text.trim_matches(js_space).to_lowercase();
    let angled;
    let token = if let Some((_, tail)) = text.rsplit_once('<') {
        angled = tail.replace(['>', '"'], "");
        angled.trim_matches(js_space)
    } else {
        &text
    };
    let cleaned = token.replace(|ch| matches!(ch, '\0'..='\u{1f}'), "");
    let mut units: Vec<_> = cleaned.encode_utf16().collect();
    if let (Some(unit), Some(last)) = (trailing, units.last_mut()) {
        *last = unit;
    }
    units.truncate(200);
    units
}

/// Rebuild suggestions from active rows in worker sighting order. The first
/// copy containing an address supplies that message's sighting of it.
pub fn suggest(
    rows: &[Row],
    query: &str,
    locale: &str,
) -> Result<Vec<Person>, Box<dyn std::error::Error>> {
    let needle = needle(query);
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let mut groups = Vec::<Vec<&Row>>::new();
    let mut by_message = HashMap::new();
    for row in rows.iter().filter(|row| !row.draft) {
        let key = row
            .gmail_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .unwrap_or(&row.id);
        let index = *by_message.entry((&row.account_id, key)).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[index].push(row);
    }
    let mut by_email = HashMap::new();
    let mut ranked = Vec::<(Person, Rank)>::new();
    for group in groups {
        let mut seen = HashSet::new();
        for (row, person) in group
            .iter()
            .flat_map(|row| row.people.iter().map(move |person| (row, person)))
        {
            if person.email.is_empty() || !seen.insert(&person.email) {
                continue;
            }
            let index = *by_email.entry(&person.email).or_insert_with(|| {
                ranked.push((
                    Person {
                        email: person.email.clone(),
                        name: String::new(),
                    },
                    Rank::default(),
                ));
                ranked.len() - 1
            });
            let (slot, rank) = &mut ranked[index];
            let stamp = row.seen_at.max(0.0);
            rank.count += 1;
            if stamp >= rank.last_seen {
                rank.last_seen = stamp;
                if !person.name.is_empty() {
                    slot.name.clone_from(&person.name);
                }
            } else if slot.name.is_empty() {
                slot.name.clone_from(&person.name);
            }
        }
    }
    let matches = |text: &str| {
        text.encode_utf16()
            .collect::<Vec<_>>()
            .windows(needle.len())
            .any(|window| window == needle)
    };
    ranked.retain(|(person, _)| matches(&person.email) || matches(&person.name.to_lowercase()));
    let locale = locale.parse::<Locale>()?;
    let collation = Collator::try_new(locale.into(), Default::default())?;
    ranked.sort_by(|(left, a), (right, b)| {
        b.score()
            .total_cmp(&a.score())
            .then_with(|| b.last_seen.total_cmp(&a.last_seen))
            .then_with(|| collation.compare(&left.email, &right.email))
    });
    Ok(ranked
        .into_iter()
        .take(LIMIT)
        .map(|(person, _)| person)
        .collect())
}
