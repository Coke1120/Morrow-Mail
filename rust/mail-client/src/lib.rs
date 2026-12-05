#![forbid(unsafe_code)]

pub mod date;
pub mod gmail;
pub mod gmail_sync;
pub mod imap;
pub mod oauth_flow;
pub mod provider;
pub mod redacted_diag;

const MIB: f64 = 1_048_576.0;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Checkpoint {
    pub database_bytes: f64,
    pub journal_bytes: f64,
    pub transactions: f64,
    pub pending: bool,
    pub startup: bool,
    pub age_ms: f64,
    pub since_checkpoint_ms: f64,
    pub checkpoint_ms: f64,
}

pub fn checkpoint_delay(input: &Checkpoint) -> Option<f64> {
    let Checkpoint {
        database_bytes,
        journal_bytes,
        transactions,
        pending,
        startup,
        age_ms,
        since_checkpoint_ms,
        checkpoint_ms,
    } = *input;
    if journal_bytes == 0.0 && transactions == 0.0 && !pending {
        return None;
    }
    let byte_limit = (database_bytes / 64.0).ceil().clamp(8.0 * MIB, 64.0 * MIB)
        * if startup { 4.0 } else { 1.0 };
    if journal_bytes >= (256.0 * MIB).max(byte_limit * 4.0) {
        return Some(0.0);
    }
    let transaction_limit = (database_bytes / (2.0 * MIB)).ceil().clamp(256.0, 4096.0);
    let (base_age, age_limit) = if startup {
        (120_000.0, 1_800_000.0)
    } else {
        (60_000.0, 900_000.0)
    };
    let soft_age = ((database_bytes / (64.0 * MIB)).ceil() * base_age)
        .min(age_limit)
        .max(base_age)
        .max(checkpoint_ms * 8.0)
        .min(3_600_000.0);
    let threshold =
        journal_bytes >= byte_limit || (!startup && (transactions >= transaction_limit || pending));
    let cooldown = (checkpoint_ms * 4.0).clamp(1_000.0, 300_000.0);
    let soft_delay = if threshold { 0.0 } else { soft_age - age_ms };
    Some(
        (3_600_000.0 - age_ms)
            .max(0.0)
            .min(soft_delay.max(cooldown - since_checkpoint_ms).max(0.0)),
    )
}

pub fn checkpoint_headroom(database_bytes: f64, available_bytes: Option<f64>) -> bool {
    let Some(available) = available_bytes.filter(|n| n.is_finite() && *n >= 0.0) else {
        return true;
    };
    available
        >= database_bytes
            + (database_bytes / 20.0)
                .ceil()
                .clamp(64.0 * MIB, 512.0 * MIB)
}

pub fn checkpoint_retry(failures: f64, low_space: bool) -> f64 {
    let base = if low_space { 60_000.0 } else { 30_000.0 };
    (base * 2_f64.powf((failures - 1.0).clamp(0.0, 4.0))).min(300_000.0)
}

fn js_space(c: char) -> bool {
    matches!(c, '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' |
        '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}
