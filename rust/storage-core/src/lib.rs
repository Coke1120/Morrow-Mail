#![forbid(unsafe_code)]

//! Unified SQLite storage engine for Morrow Mail (`MailDbEngine`).
//!
//! Provides:
//! - Dual-priority Single-Writer Actor (`WritePriority::Foreground` cap 64 preempting
//!   `WritePriority::Background` cap 128) on a dedicated `morrow-sql-writer` thread.
//! - Concurrent Read Pool (`1` resident Fast 64 MiB reader + `4` Pooled 16 MiB readers
//!   with 60s idle TTL) binding `rusqlite::InterruptHandle` to `CancelToken`.
//! - Controlled `JournalPolicy` (`LiveWal` with UNC/network auto-fallback to
//!   `LiveDeleteFallback`, `StrictDelete`, idle passive WAL checkpoints, and
//!   clean-shutdown settlement back to single-file `DELETE` `[1, 1]`).
//! - Post-commit `DomainMutation` emission strictly after `tx.commit()` releases locks.

mod error;
mod policy;
mod reader;
mod writer;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use morrow_fs_guard::{ensure_clean_dir_chain, validate_single_filename};
use morrow_ipc_dispatcher::cancel::CancelToken;
use morrow_ipc_dispatcher::runtime_seam::{DomainMutation, DomainMutationSink, StorageHandle};
use rusqlite::{Connection, Transaction};

pub use error::StorageError;
pub use policy::{
    estimate_wal_frames, read_sqlite_header_versions, EffectiveJournalMode, JournalPolicy,
    WalCheckpointStats,
};
pub use reader::{ReadLane, ReadPoolStats};
pub use writer::{WritePriority, WriterShutdownOutcome, WriterStats};

use reader::ReadPool;
use writer::{SingleWriterActor, WriterLaunchConfig};

pub const DEFAULT_FOREGROUND_QUEUE_CAPACITY: usize = 64;
pub const DEFAULT_BACKGROUND_QUEUE_CAPACITY: usize = 128;
pub const DEFAULT_FAST_CACHE_KIB: i64 = -65_536;
pub const DEFAULT_POOLED_CACHE_KIB: i64 = -16_384;
pub const DEFAULT_WRITER_CACHE_KIB: i64 = -16_384;
pub const DEFAULT_POOLED_MAX_READERS: usize = 4;
pub const DEFAULT_POOLED_IDLE_TTL: Duration = Duration::from_secs(60);
pub const DEFAULT_BUSY_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_WAL_AUTOCHECKPOINT_PAGES: i64 = 1_000;
pub const DEFAULT_JOURNAL_SIZE_LIMIT_BYTES: i64 = 67_108_864;
pub const DEFAULT_IDLE_CHECKPOINT_DELAY: Duration = Duration::from_secs(15);
pub const DEFAULT_IDLE_CHECKPOINT_FRAME_THRESHOLD: u64 = 256;

/// Configuration for opening a [`MailDbEngine`].
#[derive(Clone)]
pub struct MailDbConfig {
    pub dir: PathBuf,
    pub filename: String,
    pub policy: JournalPolicy,
    pub busy_timeout_ms: u64,
    pub foreground_queue_capacity: usize,
    pub background_queue_capacity: usize,
    pub fast_cache_kib: i64,
    pub pooled_cache_kib: i64,
    pub writer_cache_kib: i64,
    pub pooled_max_readers: usize,
    pub pooled_idle_ttl: Duration,
    pub wal_autocheckpoint_pages: i64,
    pub journal_size_limit_bytes: i64,
    pub idle_checkpoint_delay: Duration,
    pub idle_checkpoint_frame_threshold: u64,
    pub initial_mutation_sinks: Vec<DomainMutationSink>,
}

impl MailDbConfig {
    /// Creates a configuration with production defaults for `mail.sqlite` in `dir`.
    pub fn new(dir: impl Into<PathBuf>, filename: impl Into<String>) -> Self {
        Self {
            dir: dir.into(),
            filename: filename.into(),
            policy: JournalPolicy::LiveWal,
            busy_timeout_ms: DEFAULT_BUSY_TIMEOUT_MS,
            foreground_queue_capacity: DEFAULT_FOREGROUND_QUEUE_CAPACITY,
            background_queue_capacity: DEFAULT_BACKGROUND_QUEUE_CAPACITY,
            fast_cache_kib: DEFAULT_FAST_CACHE_KIB,
            pooled_cache_kib: DEFAULT_POOLED_CACHE_KIB,
            writer_cache_kib: DEFAULT_WRITER_CACHE_KIB,
            pooled_max_readers: DEFAULT_POOLED_MAX_READERS,
            pooled_idle_ttl: DEFAULT_POOLED_IDLE_TTL,
            wal_autocheckpoint_pages: DEFAULT_WAL_AUTOCHECKPOINT_PAGES,
            journal_size_limit_bytes: DEFAULT_JOURNAL_SIZE_LIMIT_BYTES,
            idle_checkpoint_delay: DEFAULT_IDLE_CHECKPOINT_DELAY,
            idle_checkpoint_frame_threshold: DEFAULT_IDLE_CHECKPOINT_FRAME_THRESHOLD,
            initial_mutation_sinks: Vec::new(),
        }
    }

    pub fn with_policy(mut self, policy: JournalPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_busy_timeout_ms(mut self, busy_timeout_ms: u64) -> Self {
        self.busy_timeout_ms = busy_timeout_ms;
        self
    }

    pub fn with_pooled_idle_ttl(mut self, ttl: Duration) -> Self {
        self.pooled_idle_ttl = ttl;
        self
    }

    pub fn with_idle_checkpoint(mut self, delay: Duration, frame_threshold: u64) -> Self {
        self.idle_checkpoint_delay = delay;
        self.idle_checkpoint_frame_threshold = frame_threshold;
        self
    }

    pub fn with_mutation_sink(mut self, sink: DomainMutationSink) -> Self {
        self.initial_mutation_sinks.push(sink);
        self
    }
}

/// Combined runtime metrics for [`MailDbEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineStats {
    pub effective_mode: EffectiveJournalMode,
    pub writer: WriterStats,
    pub readers: ReadPoolStats,
    pub is_shut_down: bool,
}

/// Summary returned by [`MailDbEngine::shutdown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShutdownReport {
    pub already_shut_down: bool,
    pub settled_to_delete: bool,
    pub checkpoint: Option<WalCheckpointStats>,
}

/// Process-wide unified SQLite engine owning the Single-Writer Actor and 1+4 Read Pool.
pub struct MailDbEngine {
    canon_dir: PathBuf,
    filename: String,
    effective_mode: EffectiveJournalMode,
    writer: SingleWriterActor,
    readers: ReadPool,
    shut_down: AtomicBool,
}

impl MailDbEngine {
    /// Opens a guarded SQLite database and starts the Single-Writer Actor + Read Pool.
    pub fn open(config: MailDbConfig) -> Result<Self, StorageError> {
        validate_single_filename(&config.filename)?;
        let canon_dir = ensure_clean_dir_chain(&config.dir)?;
        let effective_mode = EffectiveJournalMode::resolve(config.policy, &canon_dir);

        let writer = SingleWriterActor::spawn(WriterLaunchConfig {
            canon_dir: canon_dir.clone(),
            filename: config.filename.clone(),
            mode: effective_mode,
            busy_timeout_ms: config.busy_timeout_ms,
            writer_cache_kib: config.writer_cache_kib,
            foreground_capacity: config.foreground_queue_capacity,
            background_capacity: config.background_queue_capacity,
            wal_autocheckpoint_pages: config.wal_autocheckpoint_pages,
            journal_size_limit_bytes: config.journal_size_limit_bytes,
            idle_checkpoint_delay: config.idle_checkpoint_delay,
            idle_checkpoint_frame_threshold: config.idle_checkpoint_frame_threshold,
            initial_sinks: config.initial_mutation_sinks,
        })?;

        let readers = ReadPool::new(
            canon_dir.clone(),
            config.filename.clone(),
            effective_mode,
            config.busy_timeout_ms,
            config.fast_cache_kib,
            config.pooled_cache_kib,
            config.pooled_max_readers,
            config.pooled_idle_ttl,
        );

        Ok(Self {
            canon_dir,
            filename: config.filename,
            effective_mode,
            writer,
            readers,
            shut_down: AtomicBool::new(false),
        })
    }

    /// Wraps an `Arc<MailDbEngine>` in a type-erased [`StorageHandle`] for `SpokeHost`.
    pub fn into_storage_handle(self: Arc<Self>) -> StorageHandle {
        StorageHandle::new(self)
    }

    /// Extracts an `Arc<MailDbEngine>` from a `SpokeHost` [`StorageHandle`].
    pub fn from_storage_handle(handle: &StorageHandle) -> Option<Arc<Self>> {
        handle.downcast_arc::<Self>()
    }

    pub fn dir(&self) -> &Path {
        &self.canon_dir
    }

    pub fn db_path(&self) -> PathBuf {
        self.canon_dir.join(&self.filename)
    }

    pub fn effective_mode(&self) -> EffectiveJournalMode {
        self.effective_mode
    }

    /// Registers a post-commit [`DomainMutationSink`].
    pub fn add_mutation_sink(&self, sink: DomainMutationSink) {
        self.writer.add_mutation_sink(sink);
    }

    /// Subscribes to post-commit [`DomainMutation`] events via a bounded channel.
    pub fn subscribe_mutations(&self, capacity: usize) -> mpsc::Receiver<DomainMutation> {
        self.writer.subscribe_mutations(capacity)
    }

    /// Executes a transactional write on the Single-Writer Actor without domain mutations.
    pub fn write<T, F>(&self, priority: WritePriority, f: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Transaction<'_>) -> Result<T, StorageError> + Send + 'static,
    {
        self.writer
            .write_with_mutations(priority, move |tx| Ok((f(tx)?, Vec::new())))
    }

    /// Executes a transactional write and emits returned [`DomainMutation`]s strictly
    /// AFTER `tx.commit()` succeeds and releases database locks.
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
        self.writer.write_with_mutations(priority, f)
    }

    /// Executes a raw closure with `&mut Connection` on the Single-Writer Actor (DDL/PRAGMA).
    pub fn write_raw<T, F>(&self, priority: WritePriority, f: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, StorageError> + Send + 'static,
    {
        self.writer.write_raw(priority, f)
    }

    /// Executes a read-only query on the requested [`ReadLane`], optionally binding
    /// `rusqlite::InterruptHandle` to `cancel`.
    pub fn read<T, F>(
        &self,
        lane: ReadLane,
        cancel: Option<&CancelToken>,
        f: F,
    ) -> Result<T, StorageError>
    where
        F: FnOnce(&Connection) -> Result<T, StorageError>,
    {
        self.readers.execute(lane, cancel, f)
    }

    /// Evicts idle pooled read connections whose age exceeds `pooled_idle_ttl`.
    pub fn evict_idle_readers(&self) -> usize {
        self.readers.evict_idle()
    }

    /// Returns a point-in-time snapshot of writer and reader pool metrics.
    pub fn stats(&self) -> EngineStats {
        EngineStats {
            effective_mode: self.effective_mode,
            writer: self.writer.stats(),
            readers: self.readers.stats(),
            is_shut_down: self.shut_down.load(Ordering::Acquire),
        }
    }

    /// Cleanly shuts down the engine:
    /// 1. Closes all read pool connections (1 Fast + up to 4 Pooled).
    /// 2. Drains queued writes on `morrow-sql-writer`.
    /// 3. In `LiveWal` mode, runs `PRAGMA wal_checkpoint(TRUNCATE)` and
    ///    `PRAGMA journal_mode = DELETE`, settling the database to single-file `[1, 1]`.
    pub fn shutdown(&self) -> Result<ShutdownReport, StorageError> {
        if self.shut_down.swap(true, Ordering::AcqRel) {
            return Ok(ShutdownReport {
                already_shut_down: true,
                settled_to_delete: false,
                checkpoint: None,
            });
        }
        // Step 1: Close every reader connection before WAL -> DELETE settlement.
        self.readers.close_all();
        // Step 2 & 3: Stop writer thread and settle WAL -> DELETE.
        let outcome = self.writer.shutdown()?;
        Ok(ShutdownReport {
            already_shut_down: false,
            settled_to_delete: outcome.settled_to_delete,
            checkpoint: outcome.checkpoint,
        })
    }
}

impl Drop for MailDbEngine {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::sync::{Barrier, Mutex};
    use std::thread;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "morrow-storage-core-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let canon = fs::canonicalize(&dir).unwrap_or(dir);
            Self(canon)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn foreground_write_preempts_queued_background_writes() {
        let dir = TestDir::new("fg-preempt");
        let engine = Arc::new(MailDbEngine::open(MailDbConfig::new(dir.path(), "mail.sqlite")).unwrap());
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch("CREATE TABLE log(seq INTEGER PRIMARY KEY AUTOINCREMENT, tag TEXT NOT NULL);")?;
                Ok(())
            })
            .unwrap();

        let (hold_entered_tx, hold_entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_hold_tx, release_hold_rx) = mpsc::sync_channel::<()>(1);

        // Occupy the single writer with one background job so subsequent jobs queue up.
        let e_hold = Arc::clone(&engine);
        let hold_thread = thread::spawn(move || {
            e_hold
                .write(WritePriority::Background, move |tx| {
                    let _ = hold_entered_tx.send(());
                    let _ = release_hold_rx.recv();
                    tx.execute("INSERT INTO log(tag) VALUES ('bg-0')", [])?;
                    Ok(())
                })
                .unwrap();
        });
        hold_entered_rx.recv().unwrap();

        // Queue 4 background writes behind the active job.
        let mut bg_threads = Vec::new();
        for idx in 1..=4 {
            let e = Arc::clone(&engine);
            bg_threads.push(thread::spawn(move || {
                e.write(WritePriority::Background, move |tx| {
                    tx.execute("INSERT INTO log(tag) VALUES (?1)", [format!("bg-{idx}")])?;
                    Ok(())
                })
                .unwrap();
            }));
        }

        // Wait until all 4 background writes are queued.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while engine.stats().writer.background_queued < 4 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(engine.stats().writer.background_queued, 4);

        // Enqueue 1 foreground write while 4 background writes are waiting.
        let e_fg = Arc::clone(&engine);
        let fg_thread = thread::spawn(move || {
            e_fg.write(WritePriority::Foreground, |tx| {
                tx.execute("INSERT INTO log(tag) VALUES ('fg-urgent')", [])?;
                Ok(())
            })
            .unwrap();
        });
        while engine.stats().writer.foreground_queued < 1 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }

        // Release the blocking job; foreground MUST execute immediately next (seq 2).
        release_hold_tx.send(()).unwrap();
        hold_thread.join().unwrap();
        fg_thread.join().unwrap();
        for t in bg_threads {
            t.join().unwrap();
        }

        let order: Vec<String> = engine
            .read(ReadLane::Fast, None, |conn| {
                let mut stmt = conn.prepare("SELECT tag FROM log ORDER BY seq ASC")?;
                let rows = stmt
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .unwrap();

        assert_eq!(order[0], "bg-0");
        assert_eq!(order[1], "fg-urgent", "Foreground write must preempt queued background writes: {order:?}");
        assert_eq!(order.len(), 6);

        let report = engine.shutdown().unwrap();
        assert!(report.settled_to_delete);
    }

    #[test]
    fn concurrent_reads_and_writes_produce_zero_sqlite_busy() {
        let dir = TestDir::new("concurrent-rw");
        let engine = Arc::new(MailDbEngine::open(MailDbConfig::new(dir.path(), "mail.sqlite")).unwrap());
        assert_eq!(engine.effective_mode(), EffectiveJournalMode::LiveWal);

        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch("CREATE TABLE messages(id INTEGER PRIMARY KEY, body TEXT NOT NULL);")?;
                Ok(())
            })
            .unwrap();

        let busy_errors = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(6));

        let mut handles = Vec::new();
        // 2 writers (1 foreground, 1 background)
        for writer_idx in 0..2 {
            let e = Arc::clone(&engine);
            let b = Arc::clone(&barrier);
            let busy = Arc::clone(&busy_errors);
            let prio = if writer_idx == 0 {
                WritePriority::Foreground
            } else {
                WritePriority::Background
            };
            handles.push(thread::spawn(move || {
                b.wait();
                for i in 0..40 {
                    let id = writer_idx * 1000 + i;
                    let res = e.write(prio, move |tx| {
                        tx.execute(
                            "INSERT INTO messages(id, body) VALUES (?1, ?2)",
                            rusqlite::params![id, format!("payload-{id}")],
                        )?;
                        Ok(())
                    });
                    if let Err(err) = res {
                        if err.code == "mail_busy" {
                            busy.fetch_add(1, Ordering::Relaxed);
                        }
                        panic!("unexpected write error: {err}");
                    }
                }
            }));
        }

        // 4 concurrent readers (1 Fast + 3 Pooled)
        for reader_idx in 0..4 {
            let e = Arc::clone(&engine);
            let b = Arc::clone(&barrier);
            let busy = Arc::clone(&busy_errors);
            let lane = if reader_idx == 0 {
                ReadLane::Fast
            } else {
                ReadLane::Pooled
            };
            handles.push(thread::spawn(move || {
                b.wait();
                for _ in 0..60 {
                    let res = e.read(lane, None, |conn| {
                        let count: i64 = conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
                        Ok(count)
                    });
                    if let Err(err) = res {
                        if err.code == "mail_busy" {
                            busy.fetch_add(1, Ordering::Relaxed);
                        }
                        panic!("unexpected read error: {err}");
                    }
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(busy_errors.load(Ordering::Relaxed), 0);

        let total: i64 = engine
            .read(ReadLane::Fast, None, |conn| {
                Ok(conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(total, 80);

        engine.shutdown().unwrap();
    }

    #[test]
    fn clean_shutdown_settles_wal_to_delete_single_file_1_1() {
        let dir = TestDir::new("clean-shutdown");
        let engine = MailDbEngine::open(MailDbConfig::new(dir.path(), "mail.sqlite")).unwrap();
        assert_eq!(engine.effective_mode(), EffectiveJournalMode::LiveWal);

        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch("CREATE TABLE items(id INTEGER PRIMARY KEY, v TEXT);")?;
                Ok(())
            })
            .unwrap();
        engine
            .write(WritePriority::Foreground, |tx| {
                tx.execute("INSERT INTO items(id, v) VALUES (1, 'hello')", [])?;
                Ok(())
            })
            .unwrap();

        // Exercise both read lanes so reader connections are open prior to shutdown.
        let _ = engine
            .read(ReadLane::Fast, None, |conn| {
                Ok(conn.query_row("SELECT v FROM items WHERE id = 1", [], |r| r.get::<_, String>(0))?)
            })
            .unwrap();
        let _ = engine
            .read(ReadLane::Pooled, None, |conn| {
                Ok(conn.query_row("SELECT v FROM items WHERE id = 1", [], |r| r.get::<_, String>(0))?)
            })
            .unwrap();

        let report = engine.shutdown().unwrap();
        assert!(!report.already_shut_down);
        assert!(report.settled_to_delete);

        let db_path = dir.path().join("mail.sqlite");
        assert_eq!(
            read_sqlite_header_versions(&db_path).unwrap(),
            [1, 1],
            "Clean shutdown must settle SQLite header back to DELETE [1, 1]"
        );
        assert!(!dir.path().join("mail.sqlite-wal").exists(), "Zero -wal sidecar after clean shutdown");
        assert!(!dir.path().join("mail.sqlite-shm").exists(), "Zero -shm sidecar after clean shutdown");

        // Idempotent second shutdown call.
        let second = engine.shutdown().unwrap();
        assert!(second.already_shut_down);
    }

    #[test]
    fn unc_path_degrades_live_wal_to_live_delete_fallback() {
        assert_eq!(
            EffectiveJournalMode::resolve(JournalPolicy::LiveWal, Path::new(r"\\fileserver\share\morrow")),
            EffectiveJournalMode::LiveDeleteFallback
        );
        assert_eq!(
            EffectiveJournalMode::resolve(JournalPolicy::LiveWal, Path::new(r"\\?\unc\fileserver\share\morrow")),
            EffectiveJournalMode::LiveDeleteFallback
        );
        assert_eq!(
            EffectiveJournalMode::resolve(JournalPolicy::LiveWal, Path::new(r"\\?\UNC\fileserver\share\morrow")),
            EffectiveJournalMode::LiveDeleteFallback
        );
        assert_eq!(
            EffectiveJournalMode::resolve(JournalPolicy::LiveWal, Path::new("/tmp/morrow-local")),
            EffectiveJournalMode::LiveWal
        );
    }

    #[test]
    fn post_commit_domain_mutations_fire_after_commit_and_skip_on_rollback() {
        let dir = TestDir::new("post-commit");
        let engine = Arc::new(MailDbEngine::open(MailDbConfig::new(dir.path(), "mail.sqlite")).unwrap());
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch("CREATE TABLE msgs(id TEXT PRIMARY KEY, read_flag INT);")?;
                Ok(())
            })
            .unwrap();

        let observed = Arc::new(Mutex::new(Vec::<(String, i64)>::new()));
        let observed_clone = Arc::clone(&observed);
        let engine_for_sink = Arc::clone(&engine);
        engine.add_mutation_sink(Arc::new(move |mutation| {
            if let DomainMutation::FlagsChanged { message_ids, .. } = mutation {
                // Reading from the engine inside the sink MUST see the committed row,
                // proving emission happens strictly after tx.commit() releases locks.
                let flag: i64 = engine_for_sink
                    .read(ReadLane::Fast, None, |conn| {
                        Ok(conn.query_row(
                            "SELECT read_flag FROM msgs WHERE id = ?1",
                            [&message_ids[0]],
                            |r| r.get(0),
                        )?)
                    })
                    .unwrap();
                observed_clone
                    .lock()
                    .unwrap()
                    .push((message_ids[0].clone(), flag));
            }
        }));

        let rx = engine.subscribe_mutations(8);

        // 1. Committed write fires mutation.
        engine
            .write_with_mutations(WritePriority::Foreground, |tx| {
                tx.execute("INSERT INTO msgs(id, read_flag) VALUES ('m1', 1)", [])?;
                Ok((
                    (),
                    vec![DomainMutation::FlagsChanged {
                        account_id: "acc-1".to_string(),
                        message_ids: vec!["m1".to_string()],
                    }],
                ))
            })
            .unwrap();

        assert_eq!(observed.lock().unwrap().as_slice(), &[("m1".to_string(), 1)]);
        let recv = rx.try_recv().unwrap();
        assert_eq!(recv.account_id(), "acc-1");

        // 2. Failed write rolls back and emits ZERO mutations.
        let err = engine
            .write_with_mutations(WritePriority::Foreground, |tx| {
                tx.execute("INSERT INTO msgs(id, read_flag) VALUES ('m2', 1)", [])?;
                Err::<((), Vec<DomainMutation>), _>(StorageError::new("mail_db", "simulated failure"))
            })
            .unwrap_err();
        assert_eq!(err.code, "mail_db");
        assert!(rx.try_recv().is_err());

        let count: i64 = engine
            .read(ReadLane::Fast, None, |conn| {
                Ok(conn.query_row("SELECT COUNT(*) FROM msgs WHERE id = 'm2'", [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(count, 0);

        engine.shutdown().unwrap();
    }

    #[test]
    fn cancel_token_interrupts_inflight_read_query() {
        let dir = TestDir::new("cancel-read");
        let engine = Arc::new(MailDbEngine::open(MailDbConfig::new(dir.path(), "mail.sqlite")).unwrap());
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch("CREATE TABLE nums(n INT);")?;
                Ok(())
            })
            .unwrap();

        let token = CancelToken::new_root();
        let token_cancel = token.clone();
        let canceler = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            token_cancel.cancel();
        });

        let res = engine.read(ReadLane::Pooled, Some(&token), |conn| {
            // Recursive CTE runs long enough to be interrupted by SQLITE_INTERRUPT.
            let val: i64 = conn.query_row(
                "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x < 100000000) SELECT SUM(x) FROM cnt",
                [],
                |r| r.get(0),
            )?;
            Ok(val)
        });
        canceler.join().unwrap();

        let err = res.expect_err("Recursive query must be interrupted by CancelToken");
        assert_eq!(err.code, "mail_cancelled");

        // Pre-cancelled token short-circuits immediately.
        let err2 = engine
            .read(ReadLane::Fast, Some(&token), |_conn| Ok(1))
            .unwrap_err();
        assert_eq!(err2.code, "mail_cancelled");

        engine.shutdown().unwrap();
    }

    #[test]
    fn pooled_reader_idle_eviction_and_storage_handle_roundtrip() {
        let dir = TestDir::new("idle-evict");
        let cfg = MailDbConfig::new(dir.path(), "mail.sqlite")
            .with_pooled_idle_ttl(Duration::from_millis(20));
        let engine = Arc::new(MailDbEngine::open(cfg).unwrap());

        let handle = Arc::clone(&engine).into_storage_handle();
        let recovered = MailDbEngine::from_storage_handle(&handle).unwrap();
        assert_eq!(recovered.db_path(), engine.db_path());

        let _ = engine
            .read(ReadLane::Pooled, None, |conn| {
                Ok(conn.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))?)
            })
            .unwrap();
        assert_eq!(engine.stats().readers.pooled_idle, 1);

        thread::sleep(Duration::from_millis(35));
        let evicted = engine.evict_idle_readers();
        assert_eq!(evicted, 1);
        assert_eq!(engine.stats().readers.pooled_idle, 0);

        engine.shutdown().unwrap();
    }

    #[test]
    fn subprocess_abort_crash_recovers_wal_on_reopen() {
        const CHILD_ENV: &str = "MORROW_STORAGE_CORE_ABORT_CHILD_DIR";

        if let Ok(child_dir) = std::env::var(CHILD_ENV) {
            let engine = MailDbEngine::open(
                MailDbConfig::new(&child_dir, "mail.sqlite")
                    // Prevent autocheckpoint so committed frames stay in -wal at abort().
                    .with_idle_checkpoint(Duration::from_secs(3600), 10_000),
            )
            .unwrap();
            engine
                .write_raw(WritePriority::Foreground, |conn| {
                    conn.pragma_update(None, "wal_autocheckpoint", 0)?;
                    conn.execute_batch("CREATE TABLE crash_test(id INTEGER PRIMARY KEY, val TEXT NOT NULL);")?;
                    Ok(())
                })
                .unwrap();
            for i in 1..=25 {
                engine
                    .write(WritePriority::Foreground, move |tx| {
                        tx.execute(
                            "INSERT INTO crash_test(id, val) VALUES (?1, ?2)",
                            rusqlite::params![i, format!("row-{i}")],
                        )?;
                        Ok(())
                    })
                    .unwrap();
            }
            // Simulate sudden power-loss / hard crash WITHOUT running Drop or shutdown().
            std::process::abort();
        }

        let dir = TestDir::new("crash-recovery");
        let exe = std::env::current_exe().unwrap();
        let status = Command::new(&exe)
            .arg("--exact")
            .arg("tests::subprocess_abort_crash_recovers_wal_on_reopen")
            .arg("--nocapture")
            .env(CHILD_ENV, dir.path())
            .status()
            .unwrap();
        assert!(!status.success(), "Child process must terminate abnormally via abort()");

        // Reopen with MailDbEngine::open: must validate sidecars, replay WAL, and preserve all 25 rows.
        let recovered = MailDbEngine::open(MailDbConfig::new(dir.path(), "mail.sqlite")).unwrap();
        let count: i64 = recovered
            .read(ReadLane::Fast, None, |conn| {
                Ok(conn.query_row("SELECT COUNT(*) FROM crash_test", [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(count, 25, "All 25 committed WAL rows must survive subprocess abort()");

        let report = recovered.shutdown().unwrap();
        assert!(report.settled_to_delete);
        assert_eq!(read_sqlite_header_versions(&dir.path().join("mail.sqlite")).unwrap(), [1, 1]);
        assert!(!dir.path().join("mail.sqlite-wal").exists());
        assert!(!dir.path().join("mail.sqlite-shm").exists());
    }

    #[test]
    fn checked_out_reader_deregisters_cancel_guard_before_checkin() {
        let dir = TestDir::new("cancel-guard-drop-order");
        let engine = MailDbEngine::open(MailDbConfig::new(dir.path(), "mail.sqlite")).unwrap();
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);")?;
                Ok(())
            })
            .unwrap();

        let old_cancel = CancelToken::new_root();
        let v1: i64 = engine
            .read(ReadLane::Fast, Some(&old_cancel), |conn| {
                Ok(conn.query_row("SELECT id FROM t", [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(v1, 1);

        // Borrow the exact same Fast connection again, then fire the old token while
        // the new read is active. Because CheckedOutReader drops its CancelCallbackGuard
        // before checkin(), cancelling old_cancel must NOT interrupt the new borrower.
        let v2: i64 = engine
            .read(ReadLane::Fast, None, |conn| {
                old_cancel.cancel();
                Ok(conn.query_row("SELECT id FROM t", [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(v2, 1);

        let report = engine.shutdown().unwrap();
        assert!(report.settled_to_delete);
    }

    #[test]
    fn shutdown_waits_for_reader_handle_drop_before_settling_wal() {
        let dir = TestDir::new("shutdown-reader-drop-order");
        let engine = Arc::new(MailDbEngine::open(MailDbConfig::new(dir.path(), "mail.sqlite")).unwrap());
        engine
            .write_raw(WritePriority::Foreground, |conn| {
                conn.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES (42);")?;
                Ok(())
            })
            .unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let reader_engine = Arc::clone(&engine);
        let reader_handle = std::thread::spawn(move || {
            reader_engine.read(ReadLane::Pooled, None, |conn| {
                let val: i64 = conn.query_row("SELECT id FROM t", [], |r| r.get(0))?;
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(val)
            })
        });

        entered_rx.recv().unwrap();

        let shutdown_engine = Arc::clone(&engine);
        let shutdown_handle = std::thread::spawn(move || shutdown_engine.shutdown());

        // Give shutdown time to mark shutting_down = true and enter close_all() wait.
        std::thread::sleep(Duration::from_millis(40));
        release_tx.send(()).unwrap();

        assert_eq!(reader_handle.join().unwrap().unwrap(), 42);
        let report = shutdown_handle.join().unwrap().unwrap();
        assert!(
            report.settled_to_delete,
            "shutdown must settle WAL to DELETE after reader handle is dropped"
        );
        assert_eq!(read_sqlite_header_versions(&dir.path().join("mail.sqlite")).unwrap(), [1, 1]);
        assert!(!dir.path().join("mail.sqlite-wal").exists());
        assert!(!dir.path().join("mail.sqlite-shm").exists());
    }

    #[cfg(unix)]
    #[test]
    fn read_sqlite_header_versions_rejects_symlink() {
        let dir = TestDir::new("header-symlink-reject");
        let engine = MailDbEngine::open(MailDbConfig::new(dir.path(), "mail.sqlite")).unwrap();
        let _ = engine.shutdown().unwrap();

        let real_db = dir.path().join("mail.sqlite");
        assert_eq!(read_sqlite_header_versions(&real_db).unwrap(), [1, 1]);

        let link_path = dir.path().join("mail-link.sqlite");
        std::os::unix::fs::symlink(&real_db, &link_path).unwrap();
        let err = read_sqlite_header_versions(&link_path)
            .expect_err("read_sqlite_header_versions must reject symlink targets via O_NOFOLLOW");
        assert_eq!(err.code, "mail_db");
    }
}
