use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use morrow_fs_guard::sqlite::{open_sqlite_guarded, SqliteOpenOptions};
use morrow_ipc_dispatcher::runtime_seam::{DomainMutation, DomainMutationSink};
use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::policy::{
    apply_writer_journal_pragmas, estimate_wal_frames, run_passive_wal_checkpoint,
    settle_wal_to_delete, EffectiveJournalMode, WalCheckpointStats,
};
use crate::StorageError;

/// Scheduling priority for writes submitted to the Single-Writer Actor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritePriority {
    /// Interactive user mutations (mark read, archive, delete, move, draft autosave, send).
    /// Always preempts queued [`Self::Background`] writes between transactions.
    Foreground,
    /// Batch sync, background body backfill, FTS catch-up, Email Brain / Timeline persistence.
    Background,
}

/// Statistics reported by [`SingleWriterActor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WriterStats {
    pub foreground_queued: usize,
    pub background_queued: usize,
    pub foreground_completed: u64,
    pub background_completed: u64,
    pub passive_checkpoints: u64,
}

/// Outcome of cleanly shutting down the writer actor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WriterShutdownOutcome {
    pub settled_to_delete: bool,
    pub checkpoint: Option<WalCheckpointStats>,
}

type WriteTask = Box<dyn FnOnce(&mut Connection, &MutationHub) + Send + 'static>;

pub struct MutationHub {
    sinks: Mutex<Vec<DomainMutationSink>>,
    channels: Mutex<Vec<mpsc::SyncSender<DomainMutation>>>,
}

impl MutationHub {
    pub fn new(initial_sinks: Vec<DomainMutationSink>) -> Self {
        Self {
            sinks: Mutex::new(initial_sinks),
            channels: Mutex::new(Vec::new()),
        }
    }

    pub fn add_sink(&self, sink: DomainMutationSink) {
        let mut sinks = self.sinks.lock().unwrap_or_else(|e| e.into_inner());
        sinks.push(sink);
    }

    pub fn subscribe(&self, capacity: usize) -> mpsc::Receiver<DomainMutation> {
        let (tx, rx) = mpsc::sync_channel(capacity.max(1));
        let mut channels = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        channels.push(tx);
        rx
    }

    /// Emits committed mutations strictly outside SQLite transactions and queue locks.
    pub fn emit_all(&self, mutations: Vec<DomainMutation>) {
        if mutations.is_empty() {
            return;
        }
        let sinks = {
            let guard = self.sinks.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        for mutation in &mutations {
            for sink in &sinks {
                sink(mutation.clone());
            }
        }
        let mut channels = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        channels.retain(|tx| {
            for mutation in &mutations {
                match tx.try_send(mutation.clone()) {
                    Ok(()) => {}
                    Err(mpsc::TrySendError::Full(_)) => {
                        // Never block the writer thread on a slow subscriber.
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        return false;
                    }
                }
            }
            true
        });
    }
}

struct QueueState {
    shutting_down: bool,
    foreground: VecDeque<WriteTask>,
    background: VecDeque<WriteTask>,
}

struct SharedQueue {
    state: Mutex<QueueState>,
    cv: Condvar,
    fg_cap: usize,
    bg_cap: usize,
    fg_completed: AtomicU64,
    bg_completed: AtomicU64,
    passive_checkpoints: AtomicU64,
}

pub struct SingleWriterActor {
    queue: Arc<SharedQueue>,
    hub: Arc<MutationHub>,
    handle: Mutex<Option<JoinHandle<Result<WriterShutdownOutcome, StorageError>>>>,
}

pub struct WriterLaunchConfig {
    pub canon_dir: PathBuf,
    pub filename: String,
    pub mode: EffectiveJournalMode,
    pub busy_timeout_ms: u64,
    pub writer_cache_kib: i64,
    pub foreground_capacity: usize,
    pub background_capacity: usize,
    pub wal_autocheckpoint_pages: i64,
    pub journal_size_limit_bytes: i64,
    pub idle_checkpoint_delay: Duration,
    pub idle_checkpoint_frame_threshold: u64,
    pub initial_sinks: Vec<DomainMutationSink>,
}

impl SingleWriterActor {
    pub fn spawn(cfg: WriterLaunchConfig) -> Result<Self, StorageError> {
        let queue = Arc::new(SharedQueue {
            state: Mutex::new(QueueState {
                shutting_down: false,
                foreground: VecDeque::new(),
                background: VecDeque::new(),
            }),
            cv: Condvar::new(),
            fg_cap: cfg.foreground_capacity.max(1),
            bg_cap: cfg.background_capacity.max(1),
            fg_completed: AtomicU64::new(0),
            bg_completed: AtomicU64::new(0),
            passive_checkpoints: AtomicU64::new(0),
        });
        let hub = Arc::new(MutationHub::new(cfg.initial_sinks));

        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), StorageError>>(1);
        let q_clone = Arc::clone(&queue);
        let hub_clone = Arc::clone(&hub);

        let handle = thread::Builder::new()
            .name("morrow-sql-writer".to_string())
            .spawn(move || {
                let opts = SqliteOpenOptions::read_write_create(
                    cfg.mode.sidecar_mode(),
                    cfg.busy_timeout_ms,
                )
                .with_cache_size_kib(cfg.writer_cache_kib);

                let mut conn = match open_sqlite_guarded(
                    Path::new(&cfg.canon_dir),
                    &cfg.filename,
                    &opts,
                ) {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = init_tx.send(Err(err.into()));
                        return Ok(WriterShutdownOutcome::default());
                    }
                };

                if let Err(err) = apply_writer_journal_pragmas(
                    &conn,
                    cfg.mode,
                    cfg.wal_autocheckpoint_pages,
                    cfg.journal_size_limit_bytes,
                ) {
                    let _ = init_tx.send(Err(err));
                    return Ok(WriterShutdownOutcome::default());
                }

                let page_size: u64 = conn
                    .pragma_query_value(None, "page_size", |row| row.get::<_, i64>(0))
                    .ok()
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(4096);

                let _ = init_tx.send(Ok(()));

                let db_path = cfg.canon_dir.join(&cfg.filename);
                let mut dirty_since_checkpoint = false;
                let mut last_write_at = Instant::now();

                loop {
                    let next_item = {
                        let mut guard = q_clone.state.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(task) = guard.foreground.pop_front() {
                                break Some((WritePriority::Foreground, task));
                            }
                            if let Some(task) = guard.background.pop_front() {
                                break Some((WritePriority::Background, task));
                            }
                            if guard.shutting_down {
                                break None;
                            }
                            if cfg.mode.is_wal() && dirty_since_checkpoint {
                                let elapsed = last_write_at.elapsed();
                                if elapsed >= cfg.idle_checkpoint_delay {
                                    drop(guard);
                                    let est_frames = estimate_wal_frames(&db_path, page_size);
                                    if est_frames > cfg.idle_checkpoint_frame_threshold {
                                        if run_passive_wal_checkpoint(&conn).is_ok() {
                                            q_clone
                                                .passive_checkpoints
                                                .fetch_add(1, Ordering::Relaxed);
                                        }
                                    }
                                    dirty_since_checkpoint = false;
                                    guard =
                                        q_clone.state.lock().unwrap_or_else(|e| e.into_inner());
                                    continue;
                                }
                                let wait_for = cfg.idle_checkpoint_delay - elapsed;
                                let (next_guard, _) = q_clone
                                    .cv
                                    .wait_timeout(guard, wait_for)
                                    .unwrap_or_else(|e| e.into_inner());
                                guard = next_guard;
                            } else {
                                guard = q_clone
                                    .cv
                                    .wait(guard)
                                    .unwrap_or_else(|e| e.into_inner());
                            }
                        }
                    };

                    match next_item {
                        Some((priority, task)) => {
                            task(&mut conn, &hub_clone);
                            match priority {
                                WritePriority::Foreground => {
                                    q_clone.fg_completed.fetch_add(1, Ordering::Relaxed);
                                }
                                WritePriority::Background => {
                                    q_clone.bg_completed.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            dirty_since_checkpoint = true;
                            last_write_at = Instant::now();
                        }
                        None => break,
                    }
                }

                let outcome = if cfg.mode.is_wal() {
                    let stats = settle_wal_to_delete(&conn)?;
                    WriterShutdownOutcome {
                        settled_to_delete: true,
                        checkpoint: Some(stats),
                    }
                } else {
                    WriterShutdownOutcome {
                        settled_to_delete: false,
                        checkpoint: None,
                    }
                };
                drop(conn);
                Ok(outcome)
            })
            .map_err(|e| {
                StorageError::new("mail_db", format!("Failed to spawn morrow-sql-writer: {e}"))
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                queue,
                hub,
                handle: Mutex::new(Some(handle)),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(StorageError::new(
                    "mail_db",
                    "morrow-sql-writer exited unexpectedly during initialization.",
                ))
            }
        }
    }

    pub fn add_mutation_sink(&self, sink: DomainMutationSink) {
        self.hub.add_sink(sink);
    }

    pub fn subscribe_mutations(&self, capacity: usize) -> mpsc::Receiver<DomainMutation> {
        self.hub.subscribe(capacity)
    }

    /// Runs a transactional write on the Single-Writer Actor.
    /// Any returned [`DomainMutation`]s are emitted strictly AFTER `tx.commit()` succeeds
    /// and releases SQLite locks.
    pub fn write_with_mutations<T, F>(
        &self,
        priority: WritePriority,
        f: F,
    ) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Transaction<'_>) -> Result<(T, Vec<DomainMutation>), StorageError>
            + Send
            + 'static,
    {
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<T, StorageError>>(1);
        let task: WriteTask = Box::new(move |conn, hub| {
            let outcome = (|| -> Result<(T, Vec<DomainMutation>), StorageError> {
                let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let (value, mutations) = f(&mut tx)?;
                tx.commit()?;
                Ok((value, mutations))
            })();
            match outcome {
                Ok((value, mutations)) => {
                    // Transaction is dropped and commit lock released before emitting events.
                    hub.emit_all(mutations);
                    let _ = reply_tx.send(Ok(value));
                }
                Err(err) => {
                    let _ = reply_tx.send(Err(err));
                }
            }
        });
        self.enqueue(priority, task)?;
        reply_rx.recv().map_err(|_| {
            StorageError::new(
                "mail_shutdown",
                "Writer actor closed before completing write request.",
            )
        })?
    }

    /// Runs a raw write closure with mutable `&mut Connection` access (for DDL/PRAGMA/migrations).
    pub fn write_raw<T, F>(&self, priority: WritePriority, f: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, StorageError> + Send + 'static,
    {
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<T, StorageError>>(1);
        let task: WriteTask = Box::new(move |conn, _hub| {
            let _ = reply_tx.send(f(conn));
        });
        self.enqueue(priority, task)?;
        reply_rx.recv().map_err(|_| {
            StorageError::new(
                "mail_shutdown",
                "Writer actor closed before completing raw write request.",
            )
        })?
    }

    fn enqueue(&self, priority: WritePriority, task: WriteTask) -> Result<(), StorageError> {
        let mut guard = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutting_down {
            return Err(StorageError::new(
                "mail_shutdown",
                "Storage engine is shutting down.",
            ));
        }
        match priority {
            WritePriority::Foreground => {
                if guard.foreground.len() >= self.queue.fg_cap {
                    return Err(StorageError::transient(
                        "mail_queue_full",
                        "Foreground write queue is full.",
                    ));
                }
                guard.foreground.push_back(task);
            }
            WritePriority::Background => {
                if guard.background.len() >= self.queue.bg_cap {
                    return Err(StorageError::transient(
                        "mail_queue_full",
                        "Background write queue is full.",
                    ));
                }
                guard.background.push_back(task);
            }
        }
        self.queue.cv.notify_one();
        Ok(())
    }

    pub fn stats(&self) -> WriterStats {
        let guard = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
        WriterStats {
            foreground_queued: guard.foreground.len(),
            background_queued: guard.background.len(),
            foreground_completed: self.queue.fg_completed.load(Ordering::Relaxed),
            background_completed: self.queue.bg_completed.load(Ordering::Relaxed),
            passive_checkpoints: self.queue.passive_checkpoints.load(Ordering::Relaxed),
        }
    }

    /// Signals the writer thread to drain queued writes, settle WAL -> DELETE if enabled,
    /// and join cleanly. Idempotent if called more than once.
    pub fn shutdown(&self) -> Result<WriterShutdownOutcome, StorageError> {
        {
            let mut guard = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutting_down = true;
            self.queue.cv.notify_all();
        }
        let handle = {
            let mut guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        match handle {
            Some(join_handle) => join_handle.join().map_err(|_| {
                StorageError::new("mail_db", "morrow-sql-writer panicked during shutdown.")
            })?,
            None => Ok(WriterShutdownOutcome::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OpenFlags;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn write_with_mutations_uses_immediate_transaction_behavior() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-writer-immediate-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let canon_dir = fs::canonicalize(&dir).unwrap();

        let actor = SingleWriterActor::spawn(WriterLaunchConfig {
            canon_dir: canon_dir.clone(),
            filename: "mail.sqlite".to_string(),
            mode: EffectiveJournalMode::LiveWal,
            busy_timeout_ms: 5_000,
            writer_cache_kib: 4096,
            foreground_capacity: 16,
            background_capacity: 16,
            wal_autocheckpoint_pages: 1000,
            journal_size_limit_bytes: 32 * 1024 * 1024,
            idle_checkpoint_delay: Duration::from_secs(60),
            idle_checkpoint_frame_threshold: 1000,
            initial_sinks: Vec::new(),
        })
        .unwrap();

        actor
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch("CREATE TABLE items (id INTEGER PRIMARY KEY);")
                    .map_err(|e| StorageError::new("mail_db", e.to_string()))
            })
            .unwrap();

        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);

        let actor = Arc::new(actor);
        let actor_bg = Arc::clone(&actor);
        let writer_handle = thread::spawn(move || {
            actor_bg
                .write_with_mutations(WritePriority::Foreground, move |tx| {
                    // Signal BEFORE issuing any INSERT/UPDATE: with TransactionBehavior::Immediate,
                    // SQLite already holds the reserved write lock on entry.
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    tx.execute("INSERT INTO items (id) VALUES (1)", [])
                        .map_err(|e| StorageError::new("mail_db", e.to_string()))?;
                    Ok(((), Vec::new()))
                })
                .unwrap();
        });

        entered_rx.recv().unwrap();

        let db_path = canon_dir.join("mail.sqlite");
        let contender = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        contender.busy_timeout(Duration::from_millis(0)).unwrap();

        // A second writer's BEGIN IMMEDIATE must fail immediately with SQLITE_BUSY because
        // write_with_mutations started with TransactionBehavior::Immediate (not DEFERRED).
        let busy_err = contender
            .execute_batch("BEGIN IMMEDIATE")
            .expect_err("expected SQLITE_BUSY while Immediate writer transaction is active");
        assert_eq!(
            busy_err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy),
            "expected DatabaseBusy, got {busy_err:?}"
        );

        let _ = release_tx.send(());
        writer_handle.join().unwrap();

        // Once committed, contender can acquire BEGIN IMMEDIATE cleanly.
        contender.execute_batch("BEGIN IMMEDIATE; COMMIT;").unwrap();
        drop(contender);

        actor.shutdown().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
