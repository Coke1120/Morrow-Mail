pub const RENEW_MS: u64 = 25 * 60 * 1000;
pub const DEBOUNCE_MS: u64 = 1_500;
pub const SAFETY_POLL_MS: u64 = 5 * 60 * 1000;
pub const UNSUPPORTED_RECHECK_MS: u64 = 15 * 60 * 1000;
pub const CLOSE_TIMEOUT_MS: u64 = 3_000;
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
