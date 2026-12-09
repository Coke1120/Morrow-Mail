pub const RENEW_MS: u64 = 25 * 60 * 1000;
pub const DEBOUNCE_MS: u64 = 1_500;
pub const SAFETY_POLL_MS: u64 = 5 * 60 * 1000;
pub const UNSUPPORTED_RECHECK_MS: u64 = 15 * 60 * 1000;
pub const CLOSE_TIMEOUT_MS: u64 = 3_000;
pub const TICK_BUDGET_MS: u64 = 25_000;
pub const TRANSIENT_BACKOFF_MS: [u64; 3] = [5_000, 15_000, 45_000];
pub const RATE_LIMIT_PAUSE_MS: u64 = 15 * 60 * 1000;
const HOLD_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Default)]
pub struct Session {
    failures: u32,
    recheck_at: u64,
    renewal_requested: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Stop,
    Hold(u64),
    Wait(u64),
    Connect,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Renew,
    Closed,
}

impl Session {
    pub fn next(&self, alive: bool, suspended: bool, pause_until: u64, now: u64) -> Next {
        if !alive {
            Next::Stop
        } else if suspended {
            Next::Hold(HOLD_MS)
        } else if pause_until > now {
            Next::Wait(pause_until - now)
        } else if self.recheck_at > now {
            Next::Wait(self.recheck_at - now)
        } else {
            Next::Connect
        }
    }

    pub fn unsupported(&mut self, now: u64) {
        self.recheck_at = now.saturating_add(UNSUPPORTED_RECHECK_MS);
    }

    pub fn resumed(&mut self) {
        self.failures = 0;
        self.recheck_at = 0;
    }

    pub fn start_idle(&mut self) -> u64 {
        self.renewal_requested = false;
        RENEW_MS
    }

    pub fn request_renewal(&mut self) {
        self.renewal_requested = true;
    }

    pub fn idle_finished(&mut self, closed: bool, started: u64, now: u64) -> Outcome {
        if !self.renewal_requested && (closed || now <= started) {
            Outcome::Closed
        } else {
            self.failures = 0;
            Outcome::Renew
        }
    }

    pub fn retry_delay(
        &mut self,
        alive: bool,
        suspended: bool,
        paused: bool,
        rate_limit: bool,
    ) -> Option<u64> {
        if !alive || suspended || paused || rate_limit {
            return None;
        }
        self.failures = self.failures.saturating_add(1);
        Some((2_000 << (self.failures - 1).min(7)).min(180_000))
    }
}

pub fn background_poll_due(healthy: bool, last_at: u64, now: u64, safety_ms: u64) -> bool {
    !healthy || i128::from(now) - i128::from(last_at) >= i128::from(safety_ms)
}

pub fn wants_idle(id: &str, imap_host: &str, transport: &str, platform: &str) -> bool {
    !id.is_empty()
        && !imap_host.is_empty()
        && transport != "gmail_api"
        && (platform.is_empty() || platform.eq_ignore_ascii_case("imap"))
}

pub fn transient_backoff_ms(consecutive_failures: u32) -> u64 {
    if consecutive_failures == 0 {
        return 0;
    }
    let idx = (consecutive_failures as usize)
        .saturating_sub(1)
        .min(TRANSIENT_BACKOFF_MS.len() - 1);
    TRANSIENT_BACKOFF_MS[idx]
}

/// Orders selectable account folders for a single bounded background sync pass:
/// starts at `next_turn % len`, places `open_folder` second when present and not
/// already first, and preserves the remaining rotation order.
pub fn select_background_folder_order(
    folders: &[String],
    next_turn: usize,
    open_folder: Option<&str>,
) -> Vec<String> {
    if folders.is_empty() {
        return Vec::new();
    }
    let len = folders.len();
    let start = next_turn % len;
    let mut rotated = Vec::with_capacity(len);
    for offset in 0..len {
        rotated.push(folders[(start + offset) % len].clone());
    }
    if let Some(open) = open_folder.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(pos) = rotated.iter().position(|f| f == open) {
            if pos > 1 {
                let item = rotated.remove(pos);
                rotated.insert(1, item);
            }
        }
    }
    rotated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_backoff_follows_5s_15s_45s_schedule() {
        assert_eq!(transient_backoff_ms(0), 0);
        assert_eq!(transient_backoff_ms(1), 5_000);
        assert_eq!(transient_backoff_ms(2), 15_000);
        assert_eq!(transient_backoff_ms(3), 45_000);
        assert_eq!(transient_backoff_ms(9), 45_000);
    }

    #[test]
    fn select_background_folder_order_rotates_and_prioritizes_open_folder_second() {
        let folders = vec![
            "INBOX".to_owned(),
            "Archive".to_owned(),
            "Sent".to_owned(),
            "Work".to_owned(),
        ];
        assert_eq!(
            select_background_folder_order(&folders, 1, Some("Work")),
            vec!["Archive", "Work", "Sent", "INBOX"]
        );
        assert_eq!(
            select_background_folder_order(&folders, 1, Some("Archive")),
            vec!["Archive", "Sent", "Work", "INBOX"]
        );
        assert!(select_background_folder_order(&[], 0, Some("INBOX")).is_empty());
    }

    #[test]
    fn session_unsupported_waits_15_minutes_before_recheck() {
        let mut sess = Session::default();
        assert_eq!(sess.next(true, false, 0, 1_000), Next::Connect);
        sess.unsupported(1_000);
        assert_eq!(
            sess.next(true, false, 0, 2_000),
            Next::Wait(UNSUPPORTED_RECHECK_MS - 1_000)
        );
        assert_eq!(
            sess.next(true, false, 0, 1_000 + UNSUPPORTED_RECHECK_MS),
            Next::Connect
        );
    }
}
