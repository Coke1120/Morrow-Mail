# Morrow Mail migration performance baseline

Measured runtime: [`ef95b46f4353f8edffcf179a2a896c0d144d994f`](https://github.com/Coke1120/Morrow-Mail/commit/ef95b46f4353f8edffcf179a2a896c0d144d994f) on `rust`, for [#874](https://github.com/Coke1120/Morrow-Mail/issues/874). The default path still uses the Electron shell, bundled renderer and JavaScript mail engine. The baseline records that path before future Rust comparisons.

## Reproduce

Run serially from this checkout or carry the two smoke-harness changes to the pinned source. Use a fresh checkout or worktree. Set `MORROW_BENCH_DIR` to a new empty directory on the volume being measured for host operations. The Electron commands use the operating system's temporary directory. Record the source SHA, OS, architecture, runtime versions and storage volume with each run.

```sh
npm ci
TMPDIR="${MORROW_BENCH_DIR:?set this to the host benchmark directory}" \
  node --expose-gc scripts/benchmark-mail-responsiveness.js --messages 10000 --thread 256 --iterations 12
TMPDIR="$MORROW_BENCH_DIR" \
  node --expose-gc scripts/benchmark-mail-responsiveness.js --messages 50000 --thread 256 --iterations 12
node_modules/.bin/electron-rebuild -f -w better-sqlite3
MORROW_BASELINE=1 node scripts/check-electron-startup.cjs
MORROW_BASELINE=1 node_modules/.bin/electron scripts/check-mail-retrieval-electron.cjs
```

The host and Electron use different native SQLite builds. Run the host benchmark before the Electron rebuild. On this machine the Node 26 Electron package install left an incomplete extraction. Running `node node_modules/electron/install.js` with Node 24 completed the pinned Electron installation.

## Measurement boundaries

- **Startup and RSS.** Benchmark mode starts Electron with a small test entry that requires the normal source main file and observes the bundled renderer's `did-finish-load` event. It measures from immediately before spawn to that event and samples the main process RSS and Electron-reported per-process working sets there. Process working sets can share pages. Each run uses an empty disposable profile, creates a Local Folder through the actual preload and host, then launches again and verifies the folder. Operating system caches were not flushed. The benchmark mode avoids the ordinary smoke harness's inspector, which timed out during this run.
- **UI latency.** The retrieval harness uses the bundled renderer and preload, real SQLite and production mail handlers for a two-account fixture, including a 6,401-message folder. It measures elapsed time from dispatch to the first observed matching list state or focused row. It includes harness dispatch and up to 25 ms between polls. The hidden Electron window runs with hardware acceleration disabled. These timings cover DOM/state completion and exclude visible paint and physical input latency.
- **Mail operations.** The standalone host benchmark measures the first 200 list rows, 256 thread headers, one cached message, a warm-cache reopen plus listing, and a persisted 40-message unchanged-sync batch. The synthetic mailbox uses 4 KiB ordinary and 64 KiB thread bodies, with both text and HTML. Timings use two warmups, then 12 observations per operation except reopen, which has three. At these sample sizes the reported p95 is the maximum observation. Host RSS is sampled after operations. The harness prohibits live provider calls.

## Results

Apple M4, 32 GiB, macOS 27.0.1 ARM64. Electron 33.4.11 embeds Node 20.18.3 and Chromium 130.0.6723.191. The launcher used Node 24.22.3, and the standalone mail benchmark used Node 26.13.1. Source and host benchmark fixtures were on a USB APFS SSD. Desktop profiles were on the internal APFS volume. See [recorded outputs](rust-874-baseline.json).

| Startup profile | Three launch-to-load samples (ms) | Main RSS range (MiB) |
| --- | --- | --- |
| Fresh | 10,867 / 1,866 / 706 | 207.88–210.17 |
| Restart | 780 / 671 / 663 | 206.78–207.67 |

| UI operation | Two observations (ms) |
| --- | --- |
| Inbox list, 200 rows | 56.76 / 53.01 |
| Attachment filter | 6.69 / 5.92 |
| Second page | 33.18 / 50.67 |
| Indexed local search | 4.66 / 5.51 |
| Reveal and focus row on page 33 | 402.63 / 320.32 |

| Host operation, 10,000 messages | p50 (ms) | p95 (ms) |
| --- | ---: | ---: |
| Cached list, 200 rows | 6.85 | 7.74 |
| Thread headers, 256 rows | 8.43 | 8.90 |
| Cached message open | 8.83 | 9.33 |
| Reopen plus first cached list | 1,818.12 | 6,277.92 |
| Unchanged sync, 40 messages | 72.76 | 1,040.24 |

The 10,000-message host run sampled up to 493.50 MiB RSS and materialized zero body bytes for both header-only reads. The 50,000-message run on USB was stopped during repeated database copies after eight minutes and yielded no timings. The first UI sample overlapped that run on the same host. Later desktop samples ran after it stopped. These observations establish this machine's starting-point measurements. The large variance and small sample counts make them unsuitable as thresholds.

Windows x64, packaged installs, visible presentation latency, provider calls and Rust replacement comparisons remain open.
