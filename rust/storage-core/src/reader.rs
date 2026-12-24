use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use morrow_fs_guard::sqlite::{open_sqlite_guarded, SqliteOpenOptions};
use morrow_ipc_dispatcher::cancel::{CancelCallbackGuard, CancelToken};
use rusqlite::{Connection, InterruptHandle};

use crate::policy::EffectiveJournalMode;
use crate::StorageError;

/// Selects which read pool lane services a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadLane {
    /// Dedicated resident fast-path reader (64 MiB cache) for foreground list/open/body reads.
    Fast,
    /// Shared pooled readers (up to 4 x 16 MiB cache, 60s idle TTL) for search/export/AI/bot reads.
    Pooled,
}

/// Runtime snapshot of read pool utilization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadPoolStats {
    pub fast_open: bool,
    pub fast_in_use: bool,
    pub pooled_idle: usize,
    pub pooled_in_use: usize,
}

struct IdleConn {
    conn: Connection,
    last_used: Instant,
}

struct ReadPoolState {
    shutting_down: bool,
    fast_conn: Option<Connection>,
    fast_in_use: bool,
    pooled_idle: VecDeque<IdleConn>,
    pooled_in_use: usize,
    active_interrupts: Vec<(u64, Arc<InterruptHandle>)>,
    next_interrupt_id: u64,
}

pub struct ReadPool {
    canon_dir: PathBuf,
    filename: String,
    mode: EffectiveJournalMode,
    busy_timeout_ms: u64,
    fast_cache_kib: i64,
    pooled_cache_kib: i64,
    pooled_max_readers: usize,
    pooled_idle_ttl: Duration,
    state: Mutex<ReadPoolState>,
    cv: Condvar,
}

struct CheckedOutReader<'a> {
    pool: &'a ReadPool,
    lane: ReadLane,
    conn: Option<Connection>,
    interrupt_id: u64,
    _cancel_guard: Option<CancelCallbackGuard>,
}

impl Drop for CheckedOutReader<'_> {
    fn drop(&mut self) {
        // Deregister the cancel callback BEFORE returning the connection to the pool
        // so a concurrent cancel of the old token cannot interrupt the next borrower.
        let _ = self._cancel_guard.take();
        let conn = self.conn.take();
        self.pool.checkin(self.lane, conn, self.interrupt_id);
    }
}

impl ReadPool {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        canon_dir: PathBuf,
        filename: String,
        mode: EffectiveJournalMode,
        busy_timeout_ms: u64,
        fast_cache_kib: i64,
        pooled_cache_kib: i64,
        pooled_max_readers: usize,
        pooled_idle_ttl: Duration,
    ) -> Self {
        Self {
            canon_dir,
            filename,
            mode,
            busy_timeout_ms,
            fast_cache_kib,
            pooled_cache_kib,
            pooled_max_readers: pooled_max_readers.max(1),
            pooled_idle_ttl,
            state: Mutex::new(ReadPoolState {
                shutting_down: false,
                fast_conn: None,
                fast_in_use: false,
                pooled_idle: VecDeque::new(),
                pooled_in_use: 0,
                active_interrupts: Vec::new(),
                next_interrupt_id: 1,
            }),
            cv: Condvar::new(),
        }
    }

    fn open_readonly_conn(&self, cache_kib: i64) -> Result<Connection, StorageError> {
        let opts = SqliteOpenOptions::read_only(self.mode.sidecar_mode(), self.busy_timeout_ms)
            .with_cache_size_kib(cache_kib);
        let conn = open_sqlite_guarded(Path::new(&self.canon_dir), &self.filename, &opts)?;
        Ok(conn)
    }

    /// Executes a read-only closure on a connection from the selected lane.
    /// Automatically binds `rusqlite::InterruptHandle` to `cancel` when provided.
    pub fn execute<T, F>(
        &self,
        lane: ReadLane,
        cancel: Option<&CancelToken>,
        f: F,
    ) -> Result<T, StorageError>
    where
        F: FnOnce(&Connection) -> Result<T, StorageError>,
    {
        if let Some(token) = cancel {
            if token.is_cancelled() {
                return Err(StorageError::new(
                    "mail_cancelled",
                    "Read request cancelled before acquiring connection.",
                ));
            }
        }

        let checked_out = self.checkout(lane, cancel)?;
        let conn = checked_out
            .conn
            .as_ref()
            .ok_or_else(|| StorageError::new("mail_db", "Missing checked-out reader connection."))?;

        if let Some(token) = cancel {
            if token.is_cancelled() {
                return Err(StorageError::new(
                    "mail_cancelled",
                    "Read request cancelled after acquiring connection.",
                ));
            }
        }

        f(conn)
    }

    fn checkout<'a>(
        &'a self,
        lane: ReadLane,
        cancel: Option<&CancelToken>,
    ) -> Result<CheckedOutReader<'a>, StorageError> {
        let conn = match lane {
            ReadLane::Fast => self.checkout_fast(cancel)?,
            ReadLane::Pooled => self.checkout_pooled(cancel)?,
        };

        let interrupt = Arc::new(conn.get_interrupt_handle());
        let cancel_guard = cancel.map(|token| {
            let handle = Arc::clone(&interrupt);
            token.on_cancel(move || {
                handle.interrupt();
            })
        });

        let interrupt_id = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutting_down {
                drop(state);
                drop(cancel_guard);
                drop(conn);
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                match lane {
                    ReadLane::Fast => {
                        guard.fast_in_use = false;
                    }
                    ReadLane::Pooled => {
                        guard.pooled_in_use = guard.pooled_in_use.saturating_sub(1);
                    }
                }
                self.cv.notify_all();
                return Err(StorageError::new(
                    "mail_closed",
                    "Storage engine is shutting down.",
                ));
            }
            let id = state.next_interrupt_id;
            state.next_interrupt_id = state.next_interrupt_id.wrapping_add(1).max(1);
            state.active_interrupts.push((id, interrupt));
            id
        };

        Ok(CheckedOutReader {
            pool: self,
            lane,
            conn: Some(conn),
            interrupt_id,
            _cancel_guard: cancel_guard,
        })
    }

    fn checkout_fast(&self, cancel: Option<&CancelToken>) -> Result<Connection, StorageError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.shutting_down {
                return Err(StorageError::new(
                    "mail_shutdown",
                    "Storage engine is shutting down.",
                ));
            }
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(StorageError::new(
                    "mail_cancelled",
                    "Read request cancelled while waiting for fast reader.",
                ));
            }
            if !state.fast_in_use {
                state.fast_in_use = true;
                if let Some(conn) = state.fast_conn.take() {
                    return Ok(conn);
                }
                drop(state);
                match self.open_readonly_conn(self.fast_cache_kib) {
                    Ok(conn) => {
                        let shutting_down = {
                            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.shutting_down
                        };
                        if shutting_down {
                            drop(conn);
                            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.fast_in_use = false;
                            self.cv.notify_all();
                            return Err(StorageError::new(
                                "mail_closed",
                                "Storage engine is shutting down.",
                            ));
                        }
                        return Ok(conn);
                    }
                    Err(err) => {
                        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.fast_in_use = false;
                        self.cv.notify_all();
                        return Err(err);
                    }
                }
            }
            let (next_state, _) = self
                .cv
                .wait_timeout(state, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner());
            state = next_state;
        }
    }

    fn checkout_pooled(&self, cancel: Option<&CancelToken>) -> Result<Connection, StorageError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let expired = Self::drain_expired_locked(&mut state, self.pooled_idle_ttl);
            if !expired.is_empty() {
                drop(state);
                drop(expired);
                state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            }

            if state.shutting_down {
                return Err(StorageError::new(
                    "mail_shutdown",
                    "Storage engine is shutting down.",
                ));
            }
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(StorageError::new(
                    "mail_cancelled",
                    "Read request cancelled while waiting for pooled reader.",
                ));
            }

            if let Some(idle) = state.pooled_idle.pop_back() {
                state.pooled_in_use += 1;
                return Ok(idle.conn);
            }

            if state.pooled_in_use < self.pooled_max_readers {
                state.pooled_in_use += 1;
                drop(state);
                match self.open_readonly_conn(self.pooled_cache_kib) {
                    Ok(conn) => {
                        let shutting_down = {
                            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.shutting_down
                        };
                        if shutting_down {
                            drop(conn);
                            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.pooled_in_use = guard.pooled_in_use.saturating_sub(1);
                            self.cv.notify_all();
                            return Err(StorageError::new(
                                "mail_closed",
                                "Storage engine is shutting down.",
                            ));
                        }
                        return Ok(conn);
                    }
                    Err(err) => {
                        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.pooled_in_use = guard.pooled_in_use.saturating_sub(1);
                        self.cv.notify_all();
                        return Err(err);
                    }
                }
            }

            let (next_state, _) = self
                .cv
                .wait_timeout(state, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner());
            state = next_state;
        }
    }

    fn checkin(&self, lane: ReadLane, conn: Option<Connection>, interrupt_id: u64) {
        let shutting_down_drop = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = state
                .active_interrupts
                .iter()
                .position(|(id, _)| *id == interrupt_id)
            {
                state.active_interrupts.swap_remove(pos);
            }
            if state.shutting_down {
                Some(conn)
            } else {
                match lane {
                    ReadLane::Fast => {
                        state.fast_in_use = false;
                        state.fast_conn = conn;
                    }
                    ReadLane::Pooled => {
                        state.pooled_in_use = state.pooled_in_use.saturating_sub(1);
                        if let Some(c) = conn {
                            state.pooled_idle.push_back(IdleConn {
                                conn: c,
                                last_used: Instant::now(),
                            });
                        }
                    }
                }
                self.cv.notify_all();
                None
            }
        };

        if let Some(conn_to_drop) = shutting_down_drop {
            // Drop the RO SQLite handle outside the mutex BEFORE decrementing
            // in-use counters and waking close_all(), preventing races with
            // settle_wal_to_delete().
            drop(conn_to_drop);
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match lane {
                ReadLane::Fast => {
                    state.fast_in_use = false;
                }
                ReadLane::Pooled => {
                    state.pooled_in_use = state.pooled_in_use.saturating_sub(1);
                }
            }
            self.cv.notify_all();
        }
    }

    fn drain_expired_locked(state: &mut ReadPoolState, ttl: Duration) -> Vec<Connection> {
        let now = Instant::now();
        let mut expired = Vec::new();
        let mut kept = VecDeque::with_capacity(state.pooled_idle.len());
        while let Some(item) = state.pooled_idle.pop_front() {
            if now.saturating_duration_since(item.last_used) >= ttl {
                expired.push(item.conn);
            } else {
                kept.push_back(item);
            }
        }
        state.pooled_idle = kept;
        expired
    }

    /// Evicts pooled idle readers that have exceeded `pooled_idle_ttl`.
    pub fn evict_idle(&self) -> usize {
        let expired = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            Self::drain_expired_locked(&mut state, self.pooled_idle_ttl)
        };
        let count = expired.len();
        drop(expired);
        count
    }

    /// Returns a snapshot of current pool utilization.
    pub fn stats(&self) -> ReadPoolStats {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        ReadPoolStats {
            fast_open: state.fast_conn.is_some() || state.fast_in_use,
            fast_in_use: state.fast_in_use,
            pooled_idle: state.pooled_idle.len(),
            pooled_in_use: state.pooled_in_use,
        }
    }

    /// Closes all idle read connections and waits for active readers to finish
    /// (interrupting them after a short grace period) so the writer can cleanly
    /// settle WAL back to DELETE mode.
    pub fn close_all(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut interrupted = false;
        loop {
            let (dropped_fast, dropped_pooled, interrupts_to_fire) = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.shutting_down = true;
                let fast = state.fast_conn.take();
                let pooled: Vec<Connection> =
                    state.pooled_idle.drain(..).map(|item| item.conn).collect();
                let still_active = state.fast_in_use || state.pooled_in_use > 0;
                if !still_active {
                    self.cv.notify_all();
                    drop(state);
                    drop(fast);
                    drop(pooled);
                    return;
                }
                let interrupts = if !interrupted && Instant::now() >= deadline {
                    interrupted = true;
                    state
                        .active_interrupts
                        .iter()
                        .map(|(_, h)| Arc::clone(h))
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                self.cv.notify_all();
                (fast, pooled, interrupts)
            };
            drop(dropped_fast);
            drop(dropped_pooled);
            for handle in interrupts_to_fire {
                handle.interrupt();
            }

            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.fast_in_use && state.pooled_in_use == 0 {
                return;
            }
            let _ = self
                .cv
                .wait_timeout(state, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}
