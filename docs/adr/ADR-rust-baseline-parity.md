# Record same-machine benchmarks and Rust migration parity

This baseline supports [#874](https://github.com/Coke1120/Morrow-Mail/issues/874) at [rust@ff4f819e321fc34580d4c64d906518c3a4003367](https://github.com/Coke1120/Morrow-Mail/commit/ff4f819e321fc34580d4c64d906518c3a4003367). It records the Electron startup path and the macOS Rust development fixture, plus paired Node/Rust outputs for completed slices. The [desktop bridge ADR](2026-12-04-rust-desktop-bridge.md) maps the full Electron channel census to its owners.

## Reproduce

Use a logged-in macOS arm64 or Windows x64 (`win32/x64`) session with Node 24 or newer, Cargo, and native toolchain prerequisites (Xcode Command Line Tools on macOS; MSVC Build Tools and Python `setuptools` on Windows). From the repository root:

```sh
npm ci
npx --no-install electron-builder install-app-deps
node scripts/bench-rust-baseline.cjs --smoke
node scripts/bench-rust-baseline.cjs
node scripts/bench-rust-baseline.cjs --scale 100k
```

The smoke run uses one sample per pair and skips both desktop launches. `--scale 100k` scales the synthetic mail fixtures to 100,000 messages/rows, takes three fresh process samples per pair, and skips graphical desktop launches. The default full run builds the pinned Cargo lockfiles in release mode, then takes three fresh process samples per pair and one run per desktop scenario. Build, synthetic fixture generation (isolated in `--seed` subprocesses so native SQLite addons are never locked in the controller process on Windows), and output comparison occur outside the timed region. Filesystem caches are left in their ordinary state. JSON lines record elapsed milliseconds and root peak resident set (`node`/`rust` tuples of `[elapsedMs, rssBytes]`) plus process-tree RSS arrays (`nodeTreeRss`/`rustTreeRss`), followed by desktop measurements in the default full run. On macOS, root RSS comes from `/usr/bin/time -lp` high-water mark and process-tree RSS polls `ps -axo pid=,ppid=,rss=` descendants; on Windows x64, a persistent PowerShell Win32 runner spawns each command suspended via `CreateProcessW`, binds it to a Win32 Job Object before `ResumeThread`, reads root peak working set via `K32GetProcessMemoryInfo`, sums Job Object descendant working sets across 20 ms ticks, and records Job Object `peakJobCommitBytes` (`PeakJobMemoryUsed`) for desktop WebView2. Electron desktop launches sum `app.getAppMetrics()` `workingSetKiB` into `processTreeRssBytes`. Because `desktop-windows` compiles `rust/desktop-fixture/smoke.js` via `include_str!`, its full run verifies `Saved theme applied` / `Rust Templates replies=4` completion, wall duration, and Job Object memory while Electron records `loadMs` and `processTreeRssBytes`. Both sides must match exactly over the comparison output, and its full SHA-256 is recorded. Fixtures use a private temporary directory and a disposable Electron profile with in-memory secrets. Benchmark output contains only sizes, timings, versions, hashes and fixed status messages.

| Workload | Full (10k) and `--scale 100k` fixture and compared entry points |
| --- | --- |
| MBOX scan | 10,000 messages (1,130,000 bytes) in full; 100,000 messages (11,300,000 bytes) in `--scale 100k`. The production `mbox-reader.entries` runs with JavaScript scanning or the opt-in `morrow-mbox-scan`. Compare every entry's offsets and raw SHA-256. |
| MBOX archive reader | The same MBOX goes through `mbox-reader.entries` and the `mbox-archive` parity executable. The latter takes precomputed LF offsets and JSON byte arrays (`43,808,431` request bytes at 100k), so the Rust time and RSS include full JSON array transport and exclude finding those offsets. |
| MBOX export framing | 4,400,000 bytes (full) or 22,000,000 bytes (`--scale 100k`) of synthetic bodies, including bare and already-quoted From lines. Compare the JavaScript quoting expression used in `mbox-export` and `morrow-mboxrd-frame`, including the helper's protocol prefix. |
| EML | A 110,074-byte message (5,000 headers in full) or 4,400,074-byte message (10,000 headers + 95,000 body lines in `--scale 100k`) passes through `readEml` with JavaScript recognition or the opt-in `morrow-eml-header`. Compare the accepted original's SHA-256. |
| MIME | 262,144 Windows-1252 bytes (helper protocol cap), decoded with `mime-decoding.decode` and `morrow-mime-decode body windows-1252`. Compare decoded bytes and the loss flag. |
| MIME header | 1,000 encoded-word pairs (51,008 bytes in full) or 4,000 pairs (204,008 bytes in `--scale 100k`), decoded with `libmime.decodeWords` and `morrow-mime-decode header`. Compare decoded text and protocol prefix. |
| ZIP CRC-32 | 16 entries × 1 MiB (full) or 96 entries × 1 MiB (`--scale 100k`, 100,663,296 bytes within the 128 MiB helper budget). The application's `zip-bytes.crc32` and the native framed checksum command return the same ordered little-endian CRCs. This measures checksums without compression. |
| SQLite FTS5 | 10,000 (full) or 100,000 (`--scale 100k`, 4,558,848 bytes) synthetic rows, 25% matches, 512 ordered row IDs returned. The same bound SQL and read-only database are used by Node's built-in SQLite and the production `morrow-cached-mail-page` SQL command. |
| SQLite mailbox search | Production-schema `messages`, `accounts`, `folders`, `message_fts_doc`, and `message_fts` (`10,000` rows in full; `100,000` rows / 217,133,056 bytes in `--scale 100k`) running 9 representative queries (Unicode/CJK prefix, account/folder/date-scoped, timeline, and sorted views), token folding, FTS5 literal phrases, and 4,000-term index capping. Node runs `host/mail/db.js` (`db.open` checkpoint copy + `Persistence` worker + `searchMessages`/`timelineSearch`); Rust runs the `sqlite-fts` parity executable read-only against the checkpoint. |
| `MORROWJ1` replay | 20 frames × 500 rows (10,000 rows in full) or 200 frames × 500 rows (`100,000` rows / 3,077,987-byte `.journal` in `--scale 100k`). Node runs `Persistence.open()` worker replay (`host/mail/persistence.js`); Rust runs `morrow_mail_storage::Storage::open()` via the `sqlite-fts` parity executable. Both verify SHA-256 headers, payload digests, generation/sequence monotonicity, and ordered row IDs. |
| Timeline AI | 128 Unicode text-splitting requests (1,708,673 JSON bytes, within the parity executable's 2 MiB stdin cap). Compare `host/timeline/extract.splitText` and the Rust timeline parity executable. Providers and model inference are outside the run. |
| IPC registry | Load the bundled renderer preload and compare the 283 invoke and 27 event names, in order, with the Rust inventory executable. Separate parity tests cover dedicated methods and rejection behavior. |

Standalone helpers include process start and transfer. The MBOX scan and EML opt-ins also include the Node host and can fall back under production rules. The separate MBOX and MIME probes verify the helper protocols. Process startup, transport and postprocessing differ across rows, so these samples characterize their stated commands and cannot establish a general replacement speedup.

## Measured results

2026-12-05 UTC, Mac mini (Apple M4, arm64), macOS 27.0.1 (26A434). Node v26.13.1, rustc 1.100.0 (0ef1bc386 2026-11-09) (Homebrew). The Node and Rust SQLite libraries report 3.54.1 and 3.51.1, respectively. Electron 33.4.11 embeds Node 20.18.3 and Chromium 130.0.6723.191. Both the full and quick runs exited successfully.

| Operation | Node median ms / MiB | Rust or opt-in median ms / MiB | Exact comparison SHA-256 |
| --- | ---: | ---: | --- |
| mbox-scan | 133.7 / 82.25 | 136.9 / 85.41 | `bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa` |
| mbox-archive | 137.9 / 82.70 | 64.8 / 111.19 | `bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa` |
| mbox-frame | 109.3 / 101.27 | 9.2 / 8.08 | `0c5c5cedc1195705d8adce0ddf5e6e917111a132f35edaed0a2a2619a341fcd8` |
| eml | 130.0 / 66.86 | 133.4 / 66.88 | `a1886592e3bc33a6826159bf2980c213326126735c9cb6cde6a56c0eb2049205` |
| mime | 105.5 / 55.89 | 4.6 / 2.66 | `7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344` |
| zip-crc32 | 130.7 / 64.44 | 39.6 / 1.78 | `1907a55a12ff8df9d2d27cf54032154cf880240884d1935c2fa3fe21c4b4faf3` |
| sqlite-fts | 100.7 / 46.14 | 4.7 / 3.25 | `7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc` |
| timeline | 305.9 / 92.28 | 97.2 / 7.66 | `47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb` |
| ipc | 91.9 / 45.19 | 4.1 / 1.98 | `a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0` |

| Desktop scenario | Launch to navigation completion | Memory reading | UI result |
| --- | ---: | --- | --- |
| Electron fresh disposable profile | 1202 ms | Main RSS 223,707,136 bytes | Local Folders read and creation passed |
| Electron restart of that profile | 680 ms | Main RSS 221,609,984 bytes | Created folder present |
| Rust WKWebView development fixture | 993 ms | Timed-command peak RSS 100,745,216 bytes | Templates click to two visible rows 307 ms; smoke exited after 3,461.5 ms |

Electron uses the [source startup harness](../../scripts/check-electron-startup.cjs) and its `did-finish-load` event. The Rust fixture records the start of the first main-document smoke probe after WKWebView navigation. Its Templates latency includes 50 ms polling and covers a different UI flow from Electron. The two memory figures use different sampling methods. The fixture also verified Reader, Compose and Translate behavior and received four Rust Templates replies.

Existing differential checks verified the scanner protocol and MBOX cases (2 tests), the archive import/export and recovery suite, MIME decoding (7 byte and 7 header cases, plus fallback), 28 timeline/AI fixtures, and IPC parity for 283 invokes, 27 events and 15/15/4 renderer/AI Setup/Receipt PDF methods.

<details>
<summary>Exact full-run JSONL receipt</summary>

```jsonl
{"mode":"full","revision":"ff4f819e321fc34580d4c64d906518c3a4003367","host":{"os":"27.0.1","osBuild":"26A434","cpu":"Apple M4","arch":"arm64","node":"v26.13.1","nodeSqlite":"3.54.1","rustSqlite":"3.51.1","rustc":"rustc 1.100.0 (0ef1bc386 2026-11-09) (Homebrew)"},"fixture":{"mboxMessages":10000,"sqliteRows":10000,"sqliteBytes":466944,"zipEntries":16,"zipEntryBytes":1048576,"timelineRequests":128,"archiveRequestBytes":4330907,"bytes":{"mbox-scan":1130000,"mbox-frame":4400000,"eml":110074,"mime":262144,"zip-crc32":16777216,"timeline":1708673,"sqlite-fts":107}}}
{"name":"mbox-scan","sha256":"bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa","node":[[144.3,86081536],[133.7,86245376],[133,86671360]],"rust":[[159.7,89554944],[136.9,90341376],[133.3,88702976]]}
{"name":"mbox-archive","sha256":"bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa","node":[[132.1,87015424],[141.9,86720512],[137.9,86589440]],"rust":[[124.7,116604928],[64.8,116490240],[64.7,116588544]]}
{"name":"mbox-frame","sha256":"0c5c5cedc1195705d8adce0ddf5e6e917111a132f35edaed0a2a2619a341fcd8","node":[[109.3,106299392],[109.3,106184704],[108.8,106053632]],"rust":[[31,8470528],[8.7,8470528],[9.2,8470528]]}
{"name":"eml","sha256":"a1886592e3bc33a6826159bf2980c213326126735c9cb6cde6a56c0eb2049205","node":[[131.1,69681152],[129.9,70107136],[130,70369280]],"rust":[[152.5,70074368],[130.7,70123520],[133.4,70139904]]}
{"name":"mime","sha256":"7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344","node":[[104.4,58605568],[106.5,58736640],[105.5,58589184]],"rust":[[26.1,2768896],[4.6,2785280],[4.2,2785280]]}
{"name":"zip-crc32","sha256":"1907a55a12ff8df9d2d27cf54032154cf880240884d1935c2fa3fe21c4b4faf3","node":[[135.7,67616768],[126.1,67469312],[130.7,67567616]],"rust":[[60.1,1867776],[39.6,1867776],[38.3,1867776]]}
{"name":"sqlite-fts","sha256":"7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc","node":[[100.7,48381952],[101,48250880],[92.8,48398336]],"rust":[[4.8,3407872],[4.7,3407872],[4.3,3424256]]}
{"name":"timeline","sha256":"47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb","node":[[307.5,93962240],[302,96894976],[305.9,96763904]],"rust":[[122.2,8028160],[96,8028160],[97.2,7995392]]}
{"name":"ipc","sha256":"a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0","node":[[91.5,47382528],[92.7,47382528],[91.9,47415296]],"rust":[[29.2,2080768],[3.8,2080768],[4.1,2080768]]}
{"desktop":{"electron":[{"profile":"fresh","loadMs":1202,"mainRssBytes":223707136,"processes":[{"type":"Browser","workingSetKiB":218464},{"type":"GPU","workingSetKiB":77168},{"type":"Utility","workingSetKiB":44432},{"type":"Tab","workingSetKiB":93504},{"type":"Tab","workingSetKiB":131136}],"versions":{"electron":"33.4.11","node":"20.18.3","chrome":"130.0.6723.191"}},{"profile":"restart","loadMs":680,"mainRssBytes":221609984,"processes":[{"type":"Browser","workingSetKiB":216416},{"type":"GPU","workingSetKiB":82832},{"type":"Utility","workingSetKiB":44384},{"type":"Tab","workingSetKiB":93376},{"type":"Tab","workingSetKiB":131440}],"versions":{"electron":"33.4.11","node":"20.18.3","chrome":"130.0.6723.191"}}],"native":{"loadMs":993,"templatesMs":307,"elapsedMs":3461.5,"rssBytes":100745216}}}
```

</details>

## 100k+ heavy-mail baseline (`--scale 100k`)

2026-12-05 UTC at [rust@165e2fb21b5936a1a0b373ba70187587a8314a3a](https://github.com/Coke1120/Morrow-Mail/commit/165e2fb21b5936a1a0b373ba70187587a8314a3a), Mac mini (Apple M4, arm64), macOS 27.0.1 (26A434). Node v26.13.1, rustc 1.100.0 (0ef1bc386 2026-11-09) (Homebrew), Node SQLite 3.54.1, Rust SQLite 3.51.1. Both `node scripts/bench-rust-baseline.cjs --smoke` and `node scripts/bench-rust-baseline.cjs --scale 100k` exited 0 with exact SHA-256 parity across all 12 pairs.

- **Fixture scale (`--scale 100k`)**: 100,000 MBOX messages (`11,300,000` bytes; `43,808,431`-byte JSON archive parity request), `22,000,000`-byte `mbox-frame` payload, `4,400,074`-byte EML (`10,000` headers + `95,000` body lines), `262,144`-byte MIME body, `204,008`-byte RFC 2047 MIME header (`4,000` encoded-word pairs), `96` × `1 MiB` (`100,663,296` bytes) ZIP CRC-32 entries, `100,000` SQLite FTS5 rows (`4,558,848` bytes), `100,000` production-schema `messages` + `message_fts` rows (`217,133,056` bytes, 9 search/timeline/sort queries), and `200` `MORROWJ1` frames / `100,000` rows (`3,077,987`-byte `.journal`).

| Operation | Node median ms / MiB | Rust or opt-in median ms / MiB | Exact comparison SHA-256 |
| --- | ---: | ---: | --- |
| mbox-scan | 597.3 / 187.78 | 575.6 / 196.02 | `a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5` |
| mbox-archive | 543.6 / 199.66 | 620.4 / 1092.94 | `a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5` |
| mbox-frame | 190.0 / 289.53 | 37.1 / 24.86 | `da96eb145157a3b92775d300401ecb65f48527a88fe1814b12c4f767d3ed007d` |
| eml | 133.8 / 71.11 | 138.0 / 71.41 | `001612f7be05415e3ec4862aa6e287dcad95133966be217f5d3e054995d479d7` |
| mime | 107.2 / 55.91 | 4.9 / 2.64 | `7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344` |
| mime-header | 110.1 / 57.67 | 5.3 / 2.22 | `cf91b2dd1f57508fe76ac4a7a9e86cce7ab1ad3f0c4f62734cbd1b4191559967` |
| zip-crc32 | 295.7 / 144.42 | 213.4 / 1.78 | `19eb2eae4d1ebad1d8fc5a2a216200448b38e83b159ef788e27cc56932f5c38e` |
| sqlite-fts | 91.7 / 45.92 | 4.4 / 3.27 | `7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc` |
| sqlite-search | 951.2 / 147.67 | 672.7 / 21.42 | `97711427a193c019d2136c0960211206b621322d7ebe738607dc6007b400eda3` |
| morrowj1-replay | 259.4 / 71.75 | 160.1 / 16.55 | `ce208972713d05b68075ad36edf456bc7eb49765c2f9fc6d62288818f7d13de8` |
| timeline | 338.9 / 91.84 | 127.0 / 7.75 | `47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb` |
| ipc | 158.9 / 45.02 | 9.6 / 1.98 | `a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0` |

At 100k scale, `mbox-frame` drops peak RSS from 289.53 MiB to 24.86 MiB (~5.1× faster), `zip-crc32` drops peak RSS from 144.42 MiB to 1.78 MiB across 96 MiB of input, `sqlite-search` drops peak RSS from 147.67 MiB to 21.42 MiB (`672.7 ms` vs `951.2 ms`), and `morrowj1-replay` replays 200 frames / 100,000 rows in `160.1 ms` at `16.55 MiB` vs `259.4 ms` at `71.75 MiB` in Node. `mbox-archive`'s `1092.94 MiB` Rust RSS reflects the `parity` example's JSON integer-array `raw` transport over stdio for 100,000 entries, not streaming production import.

<details>
<summary>Exact 100k-run JSONL receipt</summary>

```jsonl
{"mode":"100k","revision":"165e2fb21b5936a1a0b373ba70187587a8314a3a","host":{"os":"27.0.1","osBuild":"26A434","cpu":"Apple M4","arch":"arm64","node":"v26.13.1","nodeSqlite":"3.54.1","rustSqlite":"3.51.1","rustc":"rustc 1.100.0 (0ef1bc386 2026-11-09) (Homebrew)"},"fixture":{"mboxMessages":100000,"sqliteRows":100000,"sqliteBytes":4558848,"searchRows":100000,"searchBytes":217133056,"searchQueries":9,"morrowJ1Frames":200,"morrowJ1Rows":100000,"morrowJ1Bytes":3077987,"zipEntries":96,"zipEntryBytes":1048576,"timelineRequests":128,"archiveRequestBytes":43808431,"bytes":{"mbox-scan":11300000,"mbox-frame":22000000,"eml":4400074,"mime":262144,"mime-header":204008,"zip-crc32":100663296,"timeline":1708673,"sqlite-fts":107,"sqlite-search":43853}}}
{"name":"mbox-scan","sha256":"a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5","node":[[747.2,217137152],[597.3,194641920],[532.3,196902912]],"rust":[[658.7,230604800],[575.6,200818688],[561.9,205537280]]}
{"name":"mbox-archive","sha256":"a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5","node":[[516.2,209354752],[553.8,233717760],[543.6,202440704]],"rust":[[668.2,1146028032],[620.4,1146060800],[608.4,1145995264]]}
{"name":"mbox-frame","sha256":"da96eb145157a3b92775d300401ecb65f48527a88fe1814b12c4f767d3ed007d","node":[[190,303448064],[198.3,303710208],[187.2,303595520]],"rust":[[46.8,26066944],[26.4,26066944],[37.1,26083328]]}
{"name":"eml","sha256":"001612f7be05415e3ec4862aa6e287dcad95133966be217f5d3e054995d479d7","node":[[135.8,74465280],[133.3,74711040],[133.8,74563584]],"rust":[[158.5,74940416],[138,74874880],[136.5,74596352]]}
{"name":"mime","sha256":"7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344","node":[[106.2,58687488],[107.5,58589184],[107.2,58621952]],"rust":[[29.7,2785280],[4.9,2768896],[4.1,2768896]]}
{"name":"mime-header","sha256":"cf91b2dd1f57508fe76ac4a7a9e86cce7ab1ad3f0c4f62734cbd1b4191559967","node":[[110.1,60735488],[109.8,60473344],[110.2,60309504]],"rust":[[5.3,2326528],[5.3,2326528],[5.3,2326528]]}
{"name":"zip-crc32","sha256":"19eb2eae4d1ebad1d8fc5a2a216200448b38e83b159ef788e27cc56932f5c38e","node":[[295.7,151486464],[300.7,151175168],[295.1,151437312]],"rust":[[232.8,1867776],[213.4,1867776],[212.2,1851392]]}
{"name":"sqlite-fts","sha256":"7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc","node":[[92.7,48005120],[89.8,48152576],[91.7,48234496]],"rust":[[4.4,3440640],[5,3424256],[4.2,3424256]]}
{"name":"sqlite-search","sha256":"97711427a193c019d2136c0960211206b621322d7ebe738607dc6007b400eda3","node":[[951.2,154845184],[942,156663808],[951.6,154796032]],"rust":[[701.9,22462464],[672.7,22380544],[651.6,22462464]]}
{"name":"morrowj1-replay","sha256":"ce208972713d05b68075ad36edf456bc7eb49765c2f9fc6d62288818f7d13de8","node":[[259.4,75169792],[281.1,75841536],[245.1,75235328]],"rust":[[160.1,17367040],[167.5,17334272],[158.4,17350656]]}
{"name":"timeline","sha256":"47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb","node":[[338.9,96960512],[325.6,96124928],[583.8,96305152]],"rust":[[127,8126464],[97.7,8126464],[134.4,8142848]]}
{"name":"ipc","sha256":"a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0","node":[[148.5,47185920],[158.9,47202304],[195,47333376]],"rust":[[57.7,2113536],[7.6,2080768],[9.6,2080768]]}
```

</details>

## macOS ARM64 `full` + process-tree RSS re-verification (`rust@6aaaa42d`)

2026-12-05 UTC at [rust@6aaaa42dde4c00ec05e2b2fa1aa92d3f7e7c82a6](https://github.com/Coke1120/Morrow-Mail/commit/6aaaa42dde4c00ec05e2b2fa1aa92d3f7e7c82a6), Mac mini (Apple M4, arm64), macOS 27.0.1 (26A434). Node v26.13.1, rustc 1.100.0 (0ef1bc386 2026-11-09) (Homebrew), Node SQLite 3.54.1, Rust SQLite 3.51.1, Electron 33.4.11 (`node 20.18.3`, `chrome 130.0.6723.191`). `--smoke` and `--scale 100k` exited 0 across all 12 pairs with identical SHA-256 outputs. In `full` mode, all 12 pairs and both Electron desktop launches (`fresh` and `restart`) passed with `processTreeRssBytes` recorded; the native `morrow-desktop-macos --smoke` check failed with exit code 1 (`Native WebView smoke failed (1)`), matching an independent `node scripts/check-rust-desktop-macos.cjs` run on unmodified `rust@6aaaa42d` (`Error: Native Reader did not close after smoke 1`, upstream `#1044` `previewReaderPdf:` / `createPDFWithConfiguration` hang outside scope).

### macOS `full` (10k) and desktop startup + process-tree RSS

| Operation | Node median ms / Root MiB / Tree MiB | Rust or opt-in median ms / Root MiB / Tree MiB | Exact comparison SHA-256 |
| --- | ---: | ---: | --- |
| mbox-scan | 135.5 / 82.52 / 82.52 | 140.9 / 85.78 / 85.78 | `bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa` |
| mbox-archive | 135.9 / 80.45 / 80.45 | 61.3 / 111.19 / 111.19 | `bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa` |
| mbox-frame | 104.7 / 101.50 / 101.50 | 8.2 / 8.08 / 8.08 | `0c5c5cedc1195705d8adce0ddf5e6e917111a132f35edaed0a2a2619a341fcd8` |
| eml | 126.7 / 66.83 / 66.83 | 130.3 / 66.83 / 66.83 | `a1886592e3bc33a6826159bf2980c213326126735c9cb6cde6a56c0eb2049205` |
| mime | 104.0 / 56.05 / 56.05 | 4.1 / 2.64 / 2.64 | `7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344` |
| mime-header | 101.1 / 53.77 / 53.77 | 3.9 / 2.05 / 2.05 | `3d10f1a4f77d9704eec569894e845046b9cb0ea888c509bb1b17b5bc93dab2cf` |
| zip-crc32 | 123.7 / 65.20 / 65.20 | 37.4 / 1.78 / 1.78 | `1907a55a12ff8df9d2d27cf54032154cf880240884d1935c2fa3fe21c4b4faf3` |
| sqlite-fts | 88.1 / 46.33 / 46.33 | 3.9 / 3.25 / 3.25 | `7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc` |
| sqlite-search | 238.9 / 94.41 / 94.41 | 57.8 / 9.88 / 9.88 | `7a06b01add118b01def4f2f9aa0d81e23abc1ca71188831421fd0aeb97e51ef8` |
| morrowj1-replay | 126.2 / 63.61 / 63.61 | 23.1 / 5.05 / 5.05 | `c065a9a56df7e4ffc62b2ad79ef00440fcd070ef6473f421d10400e52dfd8009` |
| timeline | 305.8 / 92.56 / 92.56 | 95.3 / 7.67 / 7.67 | `47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb` |
| ipc | 88.6 / 45.45 / 45.45 | 3.6 / 1.98 / 1.98 | `a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0` |

| Desktop scenario (macOS arm64) | Launch / timing | Main RSS | Process-tree RSS | Status |
| --- | ---: | ---: | ---: | --- |
| Electron fresh disposable profile | 931 ms (`did-finish-load`) | 221,560,832 bytes (211.30 MiB) | 580,648,960 bytes (553.75 MiB) | Passed (Browser/GPU/Utility/2×Tab) |
| Electron restart of that profile | 642 ms (`did-finish-load`) | 220,381,184 bytes (210.17 MiB) | 579,190,784 bytes (552.36 MiB) | Passed (Browser/GPU/Utility/2×Tab) |
| Rust WKWebView (`--smoke`) | — | — | — | Failed (`Native WebView smoke failed (1)`; `#1044` Reader PDF close hang) |

### macOS `100k` (`--scale 100k`) with process-tree RSS

| Operation | Node median ms / Root MiB / Tree MiB | Rust or opt-in median ms / Root MiB / Tree MiB | Exact comparison SHA-256 |
| --- | ---: | ---: | --- |
| mbox-scan | 518.3 / 200.23 / 200.23 | 537.0 / 197.06 / 197.06 | `a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5` |
| mbox-archive | 513.1 / 186.50 / 186.50 | 588.3 / 1092.98 / 1092.98 | `a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5` |
| mbox-frame | 170.7 / 245.69 / 245.69 | 28.1 / 24.86 / 24.86 | `da96eb145157a3b92775d300401ecb65f48527a88fe1814b12c4f767d3ed007d` |
| eml | 131.9 / 71.12 / 71.12 | 133.3 / 71.22 / 71.22 | `001612f7be05415e3ec4862aa6e287dcad95133966be217f5d3e054995d479d7` |
| mime | 105.0 / 56.09 / 56.09 | 4.4 / 2.64 / 2.64 | `7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344` |
| mime-header | 105.0 / 57.95 / 57.95 | 5.1 / 2.22 / 2.22 | `cf91b2dd1f57508fe76ac4a7a9e86cce7ab1ad3f0c4f62734cbd1b4191559967` |
| zip-crc32 | 289.5 / 144.62 / 144.62 | 208.7 / 1.78 / 1.78 | `19eb2eae4d1ebad1d8fc5a2a216200448b38e83b159ef788e27cc56932f5c38e` |
| sqlite-fts | 90.0 / 46.34 / 46.34 | 4.1 / 3.27 / 3.27 | `7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc` |
| sqlite-search | 918.9 / 147.34 / 147.34 | 638.3 / 21.22 / 21.22 | `97711427a193c019d2136c0960211206b621322d7ebe738607dc6007b400eda3` |
| morrowj1-replay | 242.9 / 72.11 / 72.11 | 157.2 / 16.50 / 16.50 | `ce208972713d05b68075ad36edf456bc7eb49765c2f9fc6d62288818f7d13de8` |
| timeline | 303.5 / 95.69 / 95.69 | 95.8 / 7.66 / 7.66 | `47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb` |
| ipc | 91.1 / 45.44 / 45.44 | 3.8 / 1.98 / 1.98 | `a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0` |

<details>
<summary>Exact macOS full + 100k JSONL receipts (rust@6aaaa42d)</summary>

```jsonl
{"mode":"full","revision":"6aaaa42dde4c00ec05e2b2fa1aa92d3f7e7c82a6","host":{"platform":"darwin","arch":"arm64","cpu":"Apple M4","node":"v26.13.1","nodeSqlite":"3.54.1","rustSqlite":"3.51.1","rustc":"rustc 1.100.0 (0ef1bc386 2026-11-09) (Homebrew)","os":"27.0.1","osBuild":"26A434"},"fixture":{"mboxMessages":10000,"sqliteRows":10000,"sqliteBytes":466944,"searchRows":10000,"searchBytes":21176320,"searchQueries":9,"morrowJ1Frames":20,"morrowJ1Rows":10000,"morrowJ1Bytes":297785,"zipEntries":16,"zipEntryBytes":1048576,"timelineRequests":128,"archiveRequestBytes":4330907,"bytes":{"mbox-scan":1130000,"mbox-frame":4400000,"eml":110074,"mime":262144,"mime-header":51008,"zip-crc32":16777216,"timeline":1708673,"sqlite-fts":107,"sqlite-search":43853}}}
{"name":"mbox-scan","sha256":"bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa","node":[[132.5,85016576],[135.5,87375872],[135.8,86523904]],"rust":[[160.8,89948160],[138.8,89604096],[140.9,90914816]],"nodeTreeRss":[85016576,87375872,86523904],"rustTreeRss":[89948160,89604096,90914816]}
{"name":"mbox-archive","sha256":"bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa","node":[[135.9,83378176],[137,85622784],[132.1,84361216]],"rust":[[113.6,116588544],[61.3,116621312],[59.7,116555776]],"nodeTreeRss":[83378176,85622784,84361216],"rustTreeRss":[116588544,116621312,116555776]}
{"name":"mbox-frame","sha256":"0c5c5cedc1195705d8adce0ddf5e6e917111a132f35edaed0a2a2619a341fcd8","node":[[104.7,106479616],[104.1,106315776],[105.2,106430464]],"rust":[[34.1,8470528],[7.9,8470528],[8.2,8470528]],"nodeTreeRss":[106479616,106315776,106430464],"rustTreeRss":[8470528,8470528,8470528]}
{"name":"eml","sha256":"a1886592e3bc33a6826159bf2980c213326126735c9cb6cde6a56c0eb2049205","node":[[127.9,70074368],[125.2,70074368],[126.7,69713920]],"rust":[[156,69730304],[130.3,70221824],[127.6,70074368]],"nodeTreeRss":[70074368,70074368,69713920],"rustTreeRss":[69730304,70221824,70074368]}
{"name":"mime","sha256":"7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344","node":[[104,58687488],[102.6,58769408],[104.9,58802176]],"rust":[[28.3,2752512],[4.1,2768896],[4,2768896]],"nodeTreeRss":[58687488,58769408,58802176],"rustTreeRss":[2752512,2768896,2768896]}
{"name":"mime-header","sha256":"3d10f1a4f77d9704eec569894e845046b9cb0ea888c509bb1b17b5bc93dab2cf","node":[[100.5,56377344],[101.1,56098816],[101.5,56492032]],"rust":[[4,2146304],[3.7,2129920],[3.9,2146304]],"nodeTreeRss":[56377344,56098816,56492032],"rustTreeRss":[2146304,2129920,2146304]}
{"name":"zip-crc32","sha256":"1907a55a12ff8df9d2d27cf54032154cf880240884d1935c2fa3fe21c4b4faf3","node":[[123.7,68370432],[123.1,68304896],[124.9,68501504]],"rust":[[62.4,1867776],[36.8,1867776],[37.4,1867776]],"nodeTreeRss":[68370432,68304896,68501504],"rustTreeRss":[1867776,1867776,1867776]}
{"name":"sqlite-fts","sha256":"7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc","node":[[90,48578560],[87.8,48644096],[88.1,48578560]],"rust":[[3.9,3424256],[3.9,3407872],[4,3407872]],"nodeTreeRss":[48578560,48644096,48578560],"rustTreeRss":[3424256,3407872,3407872]}
{"name":"sqlite-search","sha256":"7a06b01add118b01def4f2f9aa0d81e23abc1ca71188831421fd0aeb97e51ef8","node":[[238.5,99057664],[238.9,98779136],[239.7,98992128]],"rust":[[107.6,10354688],[57.8,10354688],[57.5,10485760]],"nodeTreeRss":[99057664,98779136,98992128],"rustTreeRss":[10354688,10354688,10485760]}
{"name":"morrowj1-replay","sha256":"c065a9a56df7e4ffc62b2ad79ef00440fcd070ef6473f421d10400e52dfd8009","node":[[126.2,66502656],[122.6,66699264],[130.4,66699264]],"rust":[[23.1,5292032],[22.2,5324800],[28.1,5292032]],"nodeTreeRss":[66502656,66699264,66699264],"rustTreeRss":[5292032,5324800,5292032]}
{"name":"timeline","sha256":"47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb","node":[[305.8,96305152],[307.7,97058816],[302.7,97271808]],"rust":[[125.7,8011776],[95.3,8044544],[93.8,8093696]],"nodeTreeRss":[96305152,97058816,97271808],"rustTreeRss":[8011776,8044544,8093696]}
{"name":"ipc","sha256":"a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0","node":[[88.6,47661056],[89.9,47644672],[87.8,47742976]],"rust":[[28.1,2080768],[3.4,2080768],[3.6,2080768]],"nodeTreeRss":[47661056,47644672,47742976],"rustTreeRss":[2080768,2080768,2080768]}
{"desktop":{"electron":[{"profile":"fresh","loadMs":931,"mainRssBytes":221560832,"processes":[{"type":"Browser","workingSetKiB":216368},{"type":"GPU","workingSetKiB":82528},{"type":"Utility","workingSetKiB":44480},{"type":"Tab","workingSetKiB":93008},{"type":"Tab","workingSetKiB":130656}],"versions":{"electron":"33.4.11","node":"20.18.3","chrome":"130.0.6723.191"},"processTreeRssBytes":580648960},{"profile":"restart","loadMs":642,"mainRssBytes":220381184,"processes":[{"type":"Browser","workingSetKiB":215216},{"type":"GPU","workingSetKiB":82400},{"type":"Utility","workingSetKiB":44368},{"type":"Tab","workingSetKiB":93072},{"type":"Tab","workingSetKiB":130560}],"versions":{"electron":"33.4.11","node":"20.18.3","chrome":"130.0.6723.191"},"processTreeRssBytes":579190784}],"native":{"error":"Native WebView smoke failed (1)"}}}
```

```jsonl
{"mode":"100k","revision":"6aaaa42dde4c00ec05e2b2fa1aa92d3f7e7c82a6","host":{"platform":"darwin","arch":"arm64","cpu":"Apple M4","node":"v26.13.1","nodeSqlite":"3.54.1","rustSqlite":"3.51.1","rustc":"rustc 1.100.0 (0ef1bc386 2026-11-09) (Homebrew)","os":"27.0.1","osBuild":"26A434"},"fixture":{"mboxMessages":100000,"sqliteRows":100000,"sqliteBytes":4558848,"searchRows":100000,"searchBytes":217133056,"searchQueries":9,"morrowJ1Frames":200,"morrowJ1Rows":100000,"morrowJ1Bytes":3077987,"zipEntries":96,"zipEntryBytes":1048576,"timelineRequests":128,"archiveRequestBytes":43808431,"bytes":{"mbox-scan":11300000,"mbox-frame":22000000,"eml":4400074,"mime":262144,"mime-header":204008,"zip-crc32":100663296,"timeline":1708673,"sqlite-fts":107,"sqlite-search":43853}}}
{"name":"mbox-scan","sha256":"a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5","node":[[552,209960960],[497.9,212631552],[518.3,204161024]],"rust":[[782,201900032],[537,206635008],[531.9,207519744]],"nodeTreeRss":[209960960,212631552,204161024],"rustTreeRss":[201900032,206635008,207519744]}
{"name":"mbox-archive","sha256":"a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5","node":[[513.1,192544768],[505.1,195559424],[519.9,205946880]],"rust":[[850.6,1146077184],[586,1146109952],[588.3,1146077184]],"nodeTreeRss":[192544768,195559424,205946880],"rustTreeRss":[1146077184,1146109952,1146077184]}
{"name":"mbox-frame","sha256":"da96eb145157a3b92775d300401ecb65f48527a88fe1814b12c4f767d3ed007d","node":[[166.4,257556480],[186,304103424],[170.7,257622016]],"rust":[[254.8,26066944],[28.1,26066944],[26.4,26066944]],"nodeTreeRss":[257556480,304103424,257622016],"rustTreeRss":[26066944,26066944,26066944]}
{"name":"eml","sha256":"001612f7be05415e3ec4862aa6e287dcad95133966be217f5d3e054995d479d7","node":[[151.2,74383360],[130.5,74891264],[131.9,74579968]],"rust":[[375.9,74563584],[132.5,74694656],[133.3,74678272]],"nodeTreeRss":[74383360,74891264,74579968],"rustTreeRss":[74563584,74694656,74678272]}
{"name":"mime","sha256":"7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344","node":[[106.1,58785792],[105,58818560],[103.4,58884096]],"rust":[[237.3,2768896],[4.4,2785280],[4.2,2768896]],"nodeTreeRss":[58785792,58818560,58884096],"rustTreeRss":[2768896,2785280,2768896]}
{"name":"mime-header","sha256":"cf91b2dd1f57508fe76ac4a7a9e86cce7ab1ad3f0c4f62734cbd1b4191559967","node":[[105,60456960],[104.6,60768256],[106.1,61046784]],"rust":[[5.3,2326528],[5.1,2326528],[5.1,2326528]],"nodeTreeRss":[60456960,60768256,61046784],"rustTreeRss":[2326528,2326528,2326528]}
{"name":"zip-crc32","sha256":"19eb2eae4d1ebad1d8fc5a2a216200448b38e83b159ef788e27cc56932f5c38e","node":[[290.9,151650304],[289.5,151470080],[289.1,151928832]],"rust":[[442.9,1867776],[208.7,1867776],[207.9,1867776]],"nodeTreeRss":[151650304,151470080,151928832],"rustTreeRss":[1867776,1867776,1867776]}
{"name":"sqlite-fts","sha256":"7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc","node":[[90.1,48594944],[89.2,48414720],[90,48594944]],"rust":[[4.1,3424256],[4.1,3424256],[3.9,3424256]],"nodeTreeRss":[48594944,48414720,48594944],"rustTreeRss":[3424256,3424256,3424256]}
{"name":"sqlite-search","sha256":"97711427a193c019d2136c0960211206b621322d7ebe738607dc6007b400eda3","node":[[936.3,154828800],[907.2,154501120],[918.9,154353664]],"rust":[[917.9,22249472],[638.3,22249472],[632.1,22183936]],"nodeTreeRss":[154828800,154501120,154353664],"rustTreeRss":[22249472,22249472,22183936]}
{"name":"morrowj1-replay","sha256":"ce208972713d05b68075ad36edf456bc7eb49765c2f9fc6d62288818f7d13de8","node":[[243.2,75595776],[242.9,75759616],[239.5,75612160]],"rust":[[160.6,17317888],[157.2,17301504],[150.1,17301504]],"nodeTreeRss":[75595776,75759616,75612160],"rustTreeRss":[17317888,17301504,17301504]}
{"name":"timeline","sha256":"47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb","node":[[306.1,96550912],[303.5,100335616],[303.2,115048448]],"rust":[[335,8077312],[95.8,8011776],[95.4,8028160]],"nodeTreeRss":[96550912,100335616,115048448],"rustTreeRss":[8077312,8011776,8028160]}
{"name":"ipc","sha256":"a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0","node":[[91.1,47644672],[89.1,47857664],[91.7,47628288]],"rust":[[230.8,2080768],[3.8,2080768],[3.6,2080768]],"nodeTreeRss":[47644672,47857664,47628288],"rustTreeRss":[2080768,2080768,2080768]}
```

</details>

## Windows x64 (`win32/x64`) 100k+ and `full` baseline (`windows-2022`)

2026-12-05 UTC on `windows-2022` (AMD EPYC 9V45 96-Core Processor, x64, Windows Server 2022 Datacenter `10.0.20348`, Node v24.22.3, Node SQLite 3.54.1, Rust SQLite 3.51.1, `rustc 1.100.1 (20ddd0171 2026-11-25)`), executing `rust@6aaaa42d` parity sources plus `scripts/bench-rust-baseline.cjs` in an ephemeral scoped GitHub Actions run (`47537633836`; temporary ref deleted immediately after collection). All three runs (`--smoke`, `--scale 100k`, and default `full`) exited 0 with exact SHA-256 parity across all 12 pairs and Win32 Job Object / `K32GetProcessMemoryInfo` process-tree RSS tracking.

### Windows x64 `100k` (`--scale 100k`)

| Operation | Node median ms / Root MiB / Tree MiB | Rust or opt-in median ms / Root MiB / Tree MiB | Exact comparison SHA-256 |
| --- | ---: | ---: | --- |
| mbox-scan | 1047.2 / 117.35 / 117.35 | 1101.1 / 120.96 / 131.90 | `a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5` |
| mbox-archive | 1063.7 / 111.72 / 112.25 | 1239.2 / 689.88 / 689.89 | `a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5` |
| mbox-frame | 239.3 / 292.15 / 302.73 | 52.3 / 35.68 / 46.33 | `da96eb145157a3b92775d300401ecb65f48527a88fe1814b12c4f767d3ed007d` |
| eml | 127.5 / 63.57 / 72.36 | 146.6 / 63.55 / 79.46 | `001612f7be05415e3ec4862aa6e287dcad95133966be217f5d3e054995d479d7` |
| mime | 77.2 / 50.40 / 57.75 | 15.2 / 3.63 / 3.63 | `7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344` |
| mime-header | 81.1 / 54.80 / 55.89 | 17.0 / 3.38 / 13.66 | `cf91b2dd1f57508fe76ac4a7a9e86cce7ab1ad3f0c4f62734cbd1b4191559967` |
| zip-crc32 | 266.5 / 139.46 / 150.05 | 218.3 / 3.02 / 13.33 | `19eb2eae4d1ebad1d8fc5a2a216200448b38e83b159ef788e27cc56932f5c38e` |
| sqlite-fts | 50.2 / 43.24 / 46.09 | 15.1 / 4.17 / 4.17 | `7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc` |
| sqlite-search | 1239.7 / 107.79 / 118.51 | 962.5 / 18.90 / 29.56 | `97711427a193c019d2136c0960211206b621322d7ebe738607dc6007b400eda3` |
| morrowj1-replay | 3641.5 / 72.64 / 83.43 | 3600.3 / 14.56 / 17.91 | `ce208972713d05b68075ad36edf456bc7eb49765c2f9fc6d62288818f7d13de8` |
| timeline | 331.6 / 76.77 / 82.29 | 69.8 / 8.96 / 19.38 | `47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb` |
| ipc | 48.0 / 43.20 / 43.25 | 13.6 / 3.10 / 3.10 | `a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0` |

### Windows x64 `full` (10k) and desktop startup + process-tree RSS

| Operation | Node median ms / Root MiB / Tree MiB | Rust or opt-in median ms / Root MiB / Tree MiB | Exact comparison SHA-256 |
| --- | ---: | ---: | --- |
| mbox-scan | 163.1 / 58.93 / 69.31 | 189.4 / 60.08 / 80.78 | `bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa` |
| mbox-archive | 164.4 / 58.93 / 66.98 | 140.8 / 74.93 / 74.93 | `bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa` |
| mbox-frame | 75.6 / 101.01 / 101.01 | 21.4 / 11.70 / 22.32 | `0c5c5cedc1195705d8adce0ddf5e6e917111a132f35edaed0a2a2619a341fcd8` |
| eml | 123.5 / 58.84 / 67.93 | 144.7 / 59.04 / 69.40 | `a1886592e3bc33a6826159bf2980c213326126735c9cb6cde6a56c0eb2049205` |
| mime | 78.0 / 50.16 / 57.34 | 14.9 / 3.62 / 3.62 | `7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344` |
| mime-header | 71.7 / 48.85 / 56.38 | 14.5 / 3.00 / 3.00 | `3d10f1a4f77d9704eec569894e845046b9cb0ea888c509bb1b17b5bc93dab2cf` |
| zip-crc32 | 87.3 / 59.43 / 69.63 | 48.1 / 3.02 / 13.33 | `1907a55a12ff8df9d2d27cf54032154cf880240884d1935c2fa3fe21c4b4faf3` |
| sqlite-fts | 46.8 / 42.94 / 49.79 | 14.1 / 4.17 / 4.17 | `7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc` |
| sqlite-search | 311.8 / 85.09 / 95.63 | 100.6 / 9.59 / 19.32 | `7a06b01add118b01def4f2f9aa0d81e23abc1ca71188831421fd0aeb97e51ef8` |
| morrowj1-replay | 444.0 / 64.84 / 75.44 | 363.8 / 6.54 / 16.22 | `c065a9a56df7e4ffc62b2ad79ef00440fcd070ef6473f421d10400e52dfd8009` |
| timeline | 336.5 / 76.62 / 82.13 | 70.0 / 8.98 / 19.39 | `47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb` |
| ipc | 47.1 / 42.92 / 42.92 | 13.3 / 3.10 / 3.10 | `a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0` |

| Desktop scenario (Windows x64) | Launch / timing | Main RSS | Process-tree RSS | Status |
| --- | ---: | ---: | ---: | --- |
| Electron fresh disposable profile | 2,528 ms (`did-finish-load`) | 135,016,448 bytes (128.76 MiB) | 443,777,024 bytes (423.22 MiB) | Passed (Browser/GPU/Utility/2×Tab) |
| Electron restart of that profile | 908 ms (`did-finish-load`) | 128,729,088 bytes (122.77 MiB) | 437,485,568 bytes (417.22 MiB) | Passed (Browser/GPU/Utility/2×Tab) |
| Rust WebView2 (`--smoke`) | 10,149.2 ms (wall elapsed) | 32,849,920 bytes (31.33 MiB) | 581,025,792 bytes (554.11 MiB) working set / 240,013,312 bytes (228.89 MiB) peak Job commit | Passed (`Saved theme applied`, `Rust Templates replies=4`) |

On `windows-2022`, WebView2 runs a multi-process Chromium tree sharing mapped `msedge.dll` pages across processes (`554.11 MiB` summed working set vs `228.89 MiB` unique committed Job charge, compared against Electron's `423.22 MiB` / `417.22 MiB` process-tree working sets).

<details>
<summary>Exact Windows x64 100k + full JSONL receipts (run 47537633836)</summary>

```jsonl
{"mode":"100k","revision":"4a77078ce5364058d0d6fd0ffd7e755440195c17","host":{"platform":"win32","arch":"x64","cpu":"AMD EPYC 9V45 96-Core Processor                ","node":"v24.22.3","nodeSqlite":"3.54.1","rustSqlite":"3.51.1","rustc":"rustc 1.100.1 (20ddd0171 2026-11-25)","os":"10.0.20348","osVersion":"Windows Server 2022 Datacenter"},"fixture":{"mboxMessages":100000,"sqliteRows":100000,"sqliteBytes":4558848,"searchRows":100000,"searchBytes":217133056,"searchQueries":9,"morrowJ1Frames":200,"morrowJ1Rows":100000,"morrowJ1Bytes":3077987,"zipEntries":96,"zipEntryBytes":1048576,"timelineRequests":128,"archiveRequestBytes":43808431,"bytes":{"mbox-scan":11300000,"mbox-frame":22000000,"eml":4400074,"mime":262144,"mime-header":204008,"zip-crc32":100663296,"timeline":1708673,"sqlite-fts":107,"sqlite-search":43853}}}
{"name":"mbox-scan","sha256":"a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5","node":[[1046.2,119226368],[1131.2,123895808],[1047.2,123052032]],"rust":[[1101.1,131338240],[1077.3,126832640],[1106.9,113786880]],"nodeTreeRss":[119312384,123895808,123052032],"rustTreeRss":[140038144,138305536,124874752]}
{"name":"mbox-archive","sha256":"a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5","node":[[1070.5,123170816],[1047,117129216],[1063.7,117145600]],"rust":[[1224.8,723398656],[1239.2,723394560],[1248.7,723324928]],"nodeTreeRss":[123170816,117702656,117145600],"rustTreeRss":[723398656,723394560,734511104]}
{"name":"mbox-frame","sha256":"da96eb145157a3b92775d300401ecb65f48527a88fe1814b12c4f767d3ed007d","node":[[239.3,306339840],[222.3,306413568],[266.3,306114560]],"rust":[[49.3,37396480],[59.6,37408768],[52.3,37445632]],"nodeTreeRss":[317435904,317489152,317194240],"rustTreeRss":[48582656,48590848,48578560]}
{"name":"eml","sha256":"001612f7be05415e3ec4862aa6e287dcad95133966be217f5d3e054995d479d7","node":[[127.5,66883584],[126.9,66654208],[129.4,66109440]],"rust":[[142.9,66420736],[146.6,66699264],[147.2,66633728]],"nodeTreeRss":[77963264,73076736,75870208],"rustTreeRss":[75968512,83320832,87130112]}
{"name":"mime","sha256":"7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344","node":[[93.1,52883456],[75.2,52731904],[77.2,52850688]],"rust":[[14.8,3801088],[15.2,3805184],[16.1,3805184]],"nodeTreeRss":[55803904,60571648,60555264],"rustTreeRss":[3801088,3805184,3805184]}
{"name":"mime-header","sha256":"cf91b2dd1f57508fe76ac4a7a9e86cce7ab1ad3f0c4f62734cbd1b4191559967","node":[[81.1,57348096],[80.2,57466880],[83.1,57569280]],"rust":[[16.9,3538944],[17,3543040],[17.1,3538944]],"nodeTreeRss":[58146816,61243392,58609664],"rustTreeRss":[14331904,3543040,14319616]}
{"name":"zip-crc32","sha256":"19eb2eae4d1ebad1d8fc5a2a216200448b38e83b159ef788e27cc56932f5c38e","node":[[268.2,146239488],[265,146259968],[266.5,146194432]],"rust":[[222.3,3162112],[217.2,3158016],[218.3,3162112]],"nodeTreeRss":[157343744,157356032,157298688],"rustTreeRss":[13975552,13971456,13979648]}
{"name":"sqlite-fts","sha256":"7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc","node":[[55.2,45273088],[50.2,45342720],[49,45383680]],"rust":[[15.1,4374528],[14.4,4374528],[15.2,4378624]],"nodeTreeRss":[45273088,51224576,48324608],"rustTreeRss":[4374528,4374528,4378624]}
{"name":"sqlite-search","sha256":"97711427a193c019d2136c0960211206b621322d7ebe738607dc6007b400eda3","node":[[1239.7,112951296],[1224.1,113205248],[1253.3,113025024]],"rust":[[940,19816448],[962.5,19841024],[967.6,19820544]],"nodeTreeRss":[124264448,124514304,124268544],"rustTreeRss":[30990336,31014912,30998528]}
{"name":"morrowj1-replay","sha256":"ce208972713d05b68075ad36edf456bc7eb49765c2f9fc6d62288818f7d13de8","node":[[3742.4,76173312],[3641.5,76333056],[3500.2,76169216]],"rust":[[3600.3,15687680],[3679.3,15249408],[3476.1,15265792]],"nodeTreeRss":[87486464,87633920,87482368],"rustTreeRss":[19226624,18759680,18776064]}
{"name":"timeline","sha256":"47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb","node":[[345.5,80703488],[331.6,80486400],[328.8,80498688]],"rust":[[69.8,9400320],[69,9396224],[69.9,9265152]],"nodeTreeRss":[86478848,86216704,86286336],"rustTreeRss":[20332544,20324352,20226048]}
{"name":"ipc","sha256":"a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0","node":[[48.1,45301760],[48,45355008],[46.5,45244416]],"rust":[[13.6,3256320],[13.9,3248128],[13.3,3248128]],"nodeTreeRss":[45301760,45355008,52510720],"rustTreeRss":[3256320,3248128,3248128]}
```

```jsonl
{"mode":"full","revision":"4a77078ce5364058d0d6fd0ffd7e755440195c17","host":{"platform":"win32","arch":"x64","cpu":"AMD EPYC 9V45 96-Core Processor                ","node":"v24.22.3","nodeSqlite":"3.54.1","rustSqlite":"3.51.1","rustc":"rustc 1.100.1 (20ddd0171 2026-11-25)","os":"10.0.20348","osVersion":"Windows Server 2022 Datacenter"},"fixture":{"mboxMessages":10000,"sqliteRows":10000,"sqliteBytes":466944,"searchRows":10000,"searchBytes":21176320,"searchQueries":9,"morrowJ1Frames":20,"morrowJ1Rows":10000,"morrowJ1Bytes":297785,"zipEntries":16,"zipEntryBytes":1048576,"timelineRequests":128,"archiveRequestBytes":4330907,"bytes":{"mbox-scan":1130000,"mbox-frame":4400000,"eml":110074,"mime":262144,"mime-header":51008,"zip-crc32":16777216,"timeline":1708673,"sqlite-fts":107,"sqlite-search":43853}}}
{"name":"mbox-scan","sha256":"bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa","node":[[166.3,61751296],[163.1,61792256],[162.2,62210048]],"rust":[[189.4,70590464],[192.8,63000576],[185.7,62939136]],"nodeTreeRss":[71442432,72708096,72679424],"rustTreeRss":[94097408,83554304,84705280]}
{"name":"mbox-archive","sha256":"bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa","node":[[162,62058496],[167,61730816],[164.4,61792256]],"rust":[[143.7,78569472],[140.8,78610432],[139.9,78548992]],"nodeTreeRss":[69521408,70643712,70238208],"rustTreeRss":[78569472,78610432,78548992]}
{"name":"mbox-frame","sha256":"0c5c5cedc1195705d8adce0ddf5e6e917111a132f35edaed0a2a2619a341fcd8","node":[[75.4,105914368],[75.6,105758720],[76.5,106024960]],"rust":[[21.4,12283904],[21.1,12251136],[21.9,12263424]],"nodeTreeRss":[105914368,105758720,106024960],"rustTreeRss":[23412736,23408640,14323712]}
{"name":"eml","sha256":"a1886592e3bc33a6826159bf2980c213326126735c9cb6cde6a56c0eb2049205","node":[[124.2,61702144],[123.5,61612032],[120.8,61878272]],"rust":[[144.7,61980672],[146,61902848],[144.1,61714432]],"nodeTreeRss":[71229440,72871936,65441792],"rustTreeRss":[72769536,71421952,78790656]}
{"name":"mime","sha256":"7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344","node":[[78,52789248],[77.4,52596736],[78,52596736]],"rust":[[14.7,3801088],[15.2,3801088],[14.9,3805184]],"nodeTreeRss":[60178432,60125184,58982400],"rustTreeRss":[3801088,3801088,3805184]}
{"name":"mime-header","sha256":"3d10f1a4f77d9704eec569894e845046b9cb0ea888c509bb1b17b5bc93dab2cf","node":[[71.7,51224576],[75,51130368],[70.4,51433472]],"rust":[[14.5,3149824],[14.5,3149824],[14.5,3149824]],"nodeTreeRss":[58142720,59113472,60424192],"rustTreeRss":[3149824,3149824,3149824]}
{"name":"zip-crc32","sha256":"1907a55a12ff8df9d2d27cf54032154cf880240884d1935c2fa3fe21c4b4faf3","node":[[86.4,62312448],[88.1,62312448],[87.3,62316544]],"rust":[[48.1,3162112],[48.8,3162112],[47.6,3162112]],"nodeTreeRss":[72986624,73019392,73011200],"rustTreeRss":[13975552,13971456,13975552]}
{"name":"sqlite-fts","sha256":"7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc","node":[[48,44998656],[46.1,45039616],[46.8,45023232]],"rust":[[14.1,4374528],[14.1,4374528],[14.6,4370432]],"nodeTreeRss":[51703808,52224000,52203520],"rustTreeRss":[4374528,4374528,4370432]}
{"name":"sqlite-search","sha256":"7a06b01add118b01def4f2f9aa0d81e23abc1ca71188831421fd0aeb97e51ef8","node":[[311.8,89124864],[324.7,89567232],[307.8,89227264]],"rust":[[101,10084352],[100.6,10035200],[99.9,10055680]],"nodeTreeRss":[100274176,100679680,99704832],"rustTreeRss":[21274624,20258816,20000768]}
{"name":"morrowj1-replay","sha256":"c065a9a56df7e4ffc62b2ad79ef00440fcd070ef6473f421d10400e52dfd8009","node":[[444,67993600],[453.5,67878912],[443.8,68153344]],"rust":[[363.8,6799360],[450.9,6856704],[363,6852608]],"nodeTreeRss":[78946304,79179776,79101952],"rustTreeRss":[16785408,17014784,17010688]}
{"name":"timeline","sha256":"47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb","node":[[340,80338944],[336.5,80281600],[327.9,80474112]],"rust":[[70.5,9412608],[69.9,9404416],[70,9412608]],"nodeTreeRss":[88739840,86032384,86118400],"rustTreeRss":[20336640,20336640,20205568]}
{"name":"ipc","sha256":"a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0","node":[[48.9,45002752],[47,45002752],[47.1,44924928]],"rust":[[12.9,3248128],[13.3,3248128],[13.4,3248128]],"nodeTreeRss":[45002752,45002752,44924928],"rustTreeRss":[3248128,3248128,3248128]}
{"desktop":{"electron":[{"profile":"fresh","loadMs":2528,"mainRssBytes":135016448,"processes":[{"type":"Browser","workingSetKiB":131860},{"type":"GPU","workingSetKiB":64452},{"type":"Utility","workingSetKiB":48788},{"type":"Tab","workingSetKiB":79500},{"type":"Tab","workingSetKiB":108776}],"versions":{"electron":"33.4.11","node":"20.18.3","chrome":"130.0.6723.191"},"processTreeRssBytes":443777024},{"profile":"restart","loadMs":908,"mainRssBytes":128729088,"processes":[{"type":"Browser","workingSetKiB":125720},{"type":"GPU","workingSetKiB":63672},{"type":"Utility","workingSetKiB":48856},{"type":"Tab","workingSetKiB":77996},{"type":"Tab","workingSetKiB":110988}],"versions":{"electron":"33.4.11","node":"20.18.3","chrome":"130.0.6723.191"},"processTreeRssBytes":437485568}],"native":{"elapsedMs":10149.2,"rssBytes":32849920,"processTreeRssBytes":581025792,"peakJobCommitBytes":240013312}}}
```

</details>

## macOS ARM64 `full` + WKWebView `--smoke` post-`#1058` (`rust@094ac79d`)

2026-12-05 UTC at [rust@094ac79d68ae49176b5adb993db64d3d11c458e0](https://github.com/Coke1120/Morrow-Mail/commit/094ac79d68ae49176b5adb993db64d3d11c458e0) (after `#1058` `4f479188` fixed the macOS `--smoke` Reader close bug), Mac mini (Apple M4, arm64), macOS 27.0.1 (26A434). Node v26.13.1, rustc 1.100.0 (0ef1bc386 2026-11-09) (Homebrew), Node SQLite 3.54.1, Rust SQLite 3.51.1, Electron 33.4.11 (`node 20.18.3`, `chrome 130.0.6723.191`). `node scripts/bench-rust-baseline.cjs` (`full`) exited 0 across all 12 parity pairs (identical SHA-256 outputs), both Electron launches (`fresh` and `restart`), and `morrow-desktop-macos --smoke`, closing the macOS WKWebView `--smoke` gap recorded at `rust@6aaaa42d`.

| Operation | Node median ms / Root MiB / Tree MiB | Rust or opt-in median ms / Root MiB / Tree MiB | Exact comparison SHA-256 |
| --- | ---: | ---: | --- |
| mbox-scan | 139.0 / 81.75 / 81.75 | 142.2 / 85.72 / 85.72 | `bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa` |
| mbox-archive | 139.8 / 80.92 / 80.92 | 64.9 / 111.14 / 111.14 | `bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa` |
| mbox-frame | 111.7 / 101.41 / 101.41 | 9.2 / 8.08 / 8.08 | `0c5c5cedc1195705d8adce0ddf5e6e917111a132f35edaed0a2a2619a341fcd8` |
| eml | 134.7 / 66.80 / 66.80 | 137.5 / 66.72 / 66.72 | `a1886592e3bc33a6826159bf2980c213326126735c9cb6cde6a56c0eb2049205` |
| mime | 107.8 / 56.19 / 56.19 | 5.1 / 2.64 / 2.64 | `7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344` |
| mime-header | 107.7 / 53.84 / 53.84 | 4.6 / 2.05 / 2.05 | `3d10f1a4f77d9704eec569894e845046b9cb0ea888c509bb1b17b5bc93dab2cf` |
| zip-crc32 | 130.0 / 65.30 / 65.30 | 40.2 / 1.78 / 1.78 | `1907a55a12ff8df9d2d27cf54032154cf880240884d1935c2fa3fe21c4b4faf3` |
| sqlite-fts | 93.6 / 46.17 / 46.17 | 5.0 / 3.27 / 3.27 | `7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc` |
| sqlite-search | 261.7 / 94.56 / 94.56 | 63.1 / 9.88 / 9.88 | `7a06b01add118b01def4f2f9aa0d81e23abc1ca71188831421fd0aeb97e51ef8` |
| morrowj1-replay | 136.9 / 63.69 / 63.69 | 25.9 / 5.11 / 5.11 | `c065a9a56df7e4ffc62b2ad79ef00440fcd070ef6473f421d10400e52dfd8009` |
| timeline | 320.8 / 91.95 / 91.95 | 100.4 / 7.83 / 7.83 | `47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb` |
| ipc | 94.2 / 45.38 / 45.38 | 4.1 / 1.98 / 1.98 | `a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0` |

| Desktop scenario (macOS arm64, `rust@094ac79d`) | Launch / timing | Main / Root RSS | Process-tree RSS | Status |
| --- | ---: | ---: | ---: | --- |
| Electron fresh disposable profile | 1,204 ms (`did-finish-load`) | 216,875,008 bytes (206.83 MiB) | 567,967,744 bytes (541.66 MiB) | Passed (Browser/GPU/Utility/2×Tab) |
| Electron restart of that profile | 747 ms (`did-finish-load`) | 220,807,168 bytes (210.58 MiB) | 580,059,136 bytes (553.19 MiB) | Passed (Browser/GPU/Utility/2×Tab) |
| Rust WKWebView (`--smoke`) | 663 ms (`loadMs`); Templates 257 ms; wall 3,237 ms | 103,530,496 bytes (98.73 MiB) | 106,168,320 bytes (101.25 MiB) | Passed (`Saved theme applied`, `Rust Templates replies=4`, Reader PDF close) |

On macOS ARM64 (`rust@094ac79d`), `morrow-desktop-macos --smoke` reaches initial navigation in `663 ms` (vs `1,204 ms` Electron fresh / `747 ms` restart) with `101.25 MiB` polled process-tree peak RSS across the launcher and `morrow-webview` child (`5.35×` lower than Electron fresh `541.66 MiB`, noting that macOS WKWebView network/web-content XPC services run outside the `ps` parent-PID descendant tree).

<details>
<summary>Exact macOS full JSONL receipt (rust@094ac79d)</summary>

```jsonl
{"mode":"full","revision":"094ac79d68ae49176b5adb993db64d3d11c458e0","host":{"platform":"darwin","arch":"arm64","cpu":"Apple M4","node":"v26.13.1","nodeSqlite":"3.54.1","rustSqlite":"3.51.1","rustc":"rustc 1.100.0 (0ef1bc386 2026-11-09) (Homebrew)","os":"27.0.1","osBuild":"26A434"},"fixture":{"mboxMessages":10000,"sqliteRows":10000,"sqliteBytes":466944,"searchRows":10000,"searchBytes":21176320,"searchQueries":9,"morrowJ1Frames":20,"morrowJ1Rows":10000,"morrowJ1Bytes":297785,"zipEntries":16,"zipEntryBytes":1048576,"timelineRequests":128,"archiveRequestBytes":4330907,"bytes":{"mbox-scan":1130000,"mbox-frame":4400000,"eml":110074,"mime":262144,"mime-header":51008,"zip-crc32":16777216,"timeline":1708673,"sqlite-fts":107,"sqlite-search":43853}}}
{"name":"mbox-scan","sha256":"bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa","node":[[138.8,87572480],[139.2,85721088],[139,84574208]],"rust":[[174.2,88866816],[140.7,90095616],[142.2,89882624]],"nodeTreeRss":[87572480,85721088,84574208],"rustTreeRss":[88866816,90095616,89882624]}
{"name":"mbox-archive","sha256":"bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa","node":[[139.8,85278720],[138.2,83525632],[140,84852736]],"rust":[[124,116490240],[64.9,116539392],[64.5,116572160]],"nodeTreeRss":[85278720,83525632,84852736],"rustTreeRss":[116490240,116539392,116572160]}
{"name":"mbox-frame","sha256":"0c5c5cedc1195705d8adce0ddf5e6e917111a132f35edaed0a2a2619a341fcd8","node":[[112.1,106233856],[111.7,106381312],[111.3,106332160]],"rust":[[33.9,8470528],[8.2,8470528],[9.2,8470528]],"nodeTreeRss":[106233856,106381312,106332160],"rustTreeRss":[8470528,8470528,8470528]}
{"name":"eml","sha256":"a1886592e3bc33a6826159bf2980c213326126735c9cb6cde6a56c0eb2049205","node":[[134.7,69730304],[133.4,70041600],[136,70074368]],"rust":[[167,69959680],[137.5,69844992],[133,69992448]],"nodeTreeRss":[69730304,70041600,70074368],"rustTreeRss":[69959680,69844992,69992448]}
{"name":"mime","sha256":"7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344","node":[[110.2,59375616],[107,58720256],[107.8,58916864]],"rust":[[27.8,2768896],[5.1,2768896],[4.6,2768896]],"nodeTreeRss":[59375616,58720256,58916864],"rustTreeRss":[2768896,2768896,2768896]}
{"name":"mime-header","sha256":"3d10f1a4f77d9704eec569894e845046b9cb0ea888c509bb1b17b5bc93dab2cf","node":[[107.3,56459264],[107.7,56541184],[109.8,56180736]],"rust":[[4.5,2146304],[4.6,2129920],[4.8,2146304]],"nodeTreeRss":[56459264,56541184,56180736],"rustTreeRss":[2146304,2129920,2146304]}
{"name":"zip-crc32","sha256":"1907a55a12ff8df9d2d27cf54032154cf880240884d1935c2fa3fe21c4b4faf3","node":[[130.3,68550656],[129.7,68468736],[130,68304896]],"rust":[[64.9,1867776],[38.6,1867776],[40.2,1867776]],"nodeTreeRss":[68550656,68468736,68304896],"rustTreeRss":[1867776,1867776,1867776]}
{"name":"sqlite-fts","sha256":"7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc","node":[[93.6,48414720],[93.8,48545792],[93.1,48414720]],"rust":[[5.2,3407872],[5,3424256],[4.8,3424256]],"nodeTreeRss":[48414720,48545792,48414720],"rustTreeRss":[3407872,3424256,3424256]}
{"name":"sqlite-search","sha256":"7a06b01add118b01def4f2f9aa0d81e23abc1ca71188831421fd0aeb97e51ef8","node":[[266.3,99074048],[260.4,99336192],[261.7,99155968]],"rust":[[112.1,10354688],[62.6,10354688],[63.1,10338304]],"nodeTreeRss":[99074048,99336192,99155968],"rustTreeRss":[10354688,10354688,10338304]}
{"name":"morrowj1-replay","sha256":"c065a9a56df7e4ffc62b2ad79ef00440fcd070ef6473f421d10400e52dfd8009","node":[[135,67059712],[136.9,66781184],[141.3,66551808]],"rust":[[25.5,5357568],[25.9,5341184],[26.3,5373952]],"nodeTreeRss":[67059712,66781184,66551808],"rustTreeRss":[5357568,5341184,5373952]}
{"name":"timeline","sha256":"47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb","node":[[341.3,115703808],[317.6,95043584],[320.8,96419840]],"rust":[[128.6,8208384],[100.4,8224768],[98.7,8126464]],"nodeTreeRss":[115703808,95043584,96419840],"rustTreeRss":[8208384,8224768,8126464]}
{"name":"ipc","sha256":"a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0","node":[[93.7,47415296],[94.6,47726592],[94.2,47579136]],"rust":[[31.7,2080768],[3.9,2064384],[4.1,2080768]],"nodeTreeRss":[47415296,47726592,47579136],"rustTreeRss":[2080768,2064384,2080768]}
{"desktop":{"electron":[{"profile":"fresh","loadMs":1204,"mainRssBytes":216875008,"processes":[{"type":"Browser","workingSetKiB":211792},{"type":"GPU","workingSetKiB":75216},{"type":"Utility","workingSetKiB":44432},{"type":"Tab","workingSetKiB":93040},{"type":"Tab","workingSetKiB":130176}],"versions":{"electron":"33.4.11","node":"20.18.3","chrome":"130.0.6723.191"},"processTreeRssBytes":567967744},{"profile":"restart","loadMs":747,"mainRssBytes":220807168,"processes":[{"type":"Browser","workingSetKiB":215632},{"type":"GPU","workingSetKiB":82560},{"type":"Utility","workingSetKiB":44384},{"type":"Tab","workingSetKiB":93088},{"type":"Tab","workingSetKiB":130800}],"versions":{"electron":"33.4.11","node":"20.18.3","chrome":"130.0.6723.191"},"processTreeRssBytes":580059136}],"native":{"loadMs":663,"templatesMs":257,"elapsedMs":3237,"rssBytes":103530496,"processTreeRssBytes":106168320}}}
```

</details>

## Coverage at the pinned revision

| #874 surface | Merged slices at the pin | Coverage and gap |
| --- | --- | --- |
| Desktop and renderer | [#882](https://github.com/Coke1120/Morrow-Mail/pull/882), [#893](https://github.com/Coke1120/Morrow-Mail/pull/893), [#897](https://github.com/Coke1120/Morrow-Mail/pull/897), [#1000](https://github.com/Coke1120/Morrow-Mail/pull/1000), [#1014](https://github.com/Coke1120/Morrow-Mail/pull/1014), [#1017](https://github.com/Coke1120/Morrow-Mail/pull/1017), [#1032](https://github.com/Coke1120/Morrow-Mail/pull/1032) | Bridge census, compiled registry and development-only WKWebView/WebView2 slices. Packaged default startup, full channel dispatch, notification/lifecycle and accessibility acceptance remain open. |
| Mail services | [#1022](https://github.com/Coke1120/Morrow-Mail/pull/1022), [#1024](https://github.com/Coke1120/Morrow-Mail/pull/1024), [#1026](https://github.com/Coke1120/Morrow-Mail/pull/1026), [#1027](https://github.com/Coke1120/Morrow-Mail/pull/1027), [#1030](https://github.com/Coke1120/Morrow-Mail/pull/1030), [#1034](https://github.com/Coke1120/Morrow-Mail/pull/1034), [#1035](https://github.com/Coke1120/Morrow-Mail/pull/1035) | Standalone protocol, rules, mail policy, transfer, mailbox and Compose parity slices. Live provider send/sync/IDLE, retries, cancellation and write idempotency need end-to-end acceptance. |
| Storage and retrieval | [#913](https://github.com/Coke1120/Morrow-Mail/pull/913), [#925](https://github.com/Coke1120/Morrow-Mail/pull/925), [#1005](https://github.com/Coke1120/Morrow-Mail/pull/1005), [#1006](https://github.com/Coke1120/Morrow-Mail/pull/1006), [#1007](https://github.com/Coke1120/Morrow-Mail/pull/1007), [#1008](https://github.com/Coke1120/Morrow-Mail/pull/1008), [#1011](https://github.com/Coke1120/Morrow-Mail/pull/1011), [#1013](https://github.com/Coke1120/Morrow-Mail/pull/1013), [#1015](https://github.com/Coke1120/Morrow-Mail/pull/1015), [#1019](https://github.com/Coke1120/Morrow-Mail/pull/1019) | Opt-in cached reads, checkpointed native mail and standalone transactional journal. The measured FTS kernel does not cover production ranking, 100k-scale repair, concurrent writers or rollback. |
| Local formats | [#873](https://github.com/Coke1120/Morrow-Mail/pull/873), [#877](https://github.com/Coke1120/Morrow-Mail/pull/877), [#885](https://github.com/Coke1120/Morrow-Mail/pull/885), [#889](https://github.com/Coke1120/Morrow-Mail/pull/889), [#988](https://github.com/Coke1120/Morrow-Mail/pull/988), [#991](https://github.com/Coke1120/Morrow-Mail/pull/991), [#1009](https://github.com/Coke1120/Morrow-Mail/pull/1009), [#1010](https://github.com/Coke1120/Morrow-Mail/pull/1010), [#1018](https://github.com/Coke1120/Morrow-Mail/pull/1018), [#1028](https://github.com/Coke1120/Morrow-Mail/pull/1028), [#1033](https://github.com/Coke1120/Morrow-Mail/pull/1033) | MBOX, EML, MIME, ZIP and attachment slices. Archive workflow limits, progress, cancellation and failures have separate tests and still require native product acceptance. |
| Accounts and security boundaries | [#1025](https://github.com/Coke1120/Morrow-Mail/pull/1025), [#1029](https://github.com/Coke1120/Morrow-Mail/pull/1029) | Standalone credential contracts and updater policy. Platform secret storage, existing account/grant migration, browser callbacks, update trust and privacy boundaries require separate acceptance. |
| Calendar and AI | [#895](https://github.com/Coke1120/Morrow-Mail/pull/895), [#1002](https://github.com/Coke1120/Morrow-Mail/pull/1002), [#1021](https://github.com/Coke1120/Morrow-Mail/pull/1021), [#1023](https://github.com/Coke1120/Morrow-Mail/pull/1023) | Calendar date projection and standalone AI cores. Calendar service [#1031](https://github.com/Coke1120/Morrow-Mail/pull/1031) was outside the pin. Consent, provider integration and scheduled/background behavior require native acceptance. |
| Bot, CLI and MCP | [#922](https://github.com/Coke1120/Morrow-Mail/pull/922), [#939](https://github.com/Coke1120/Morrow-Mail/pull/939), [#946](https://github.com/Coke1120/Morrow-Mail/pull/946), [#1012](https://github.com/Coke1120/Morrow-Mail/pull/1012), [#1016](https://github.com/Coke1120/Morrow-Mail/pull/1016), [#1020](https://github.com/Coke1120/Morrow-Mail/pull/1020) | Rust negotiation, standalone client, synthetic tool preview and HTTP boundary. Released end-to-end behavior without separately installed Node requires verification. |
| Distribution | [#932](https://github.com/Coke1120/Morrow-Mail/pull/932), [#935](https://github.com/Coke1120/Morrow-Mail/pull/935), [#938](https://github.com/Coke1120/Morrow-Mail/pull/938), [#941](https://github.com/Coke1120/Morrow-Mail/pull/941), [#999](https://github.com/Coke1120/Morrow-Mail/pull/999) | macOS ARM64 ZIP and Windows x64 NSIS development fixtures and upgrade probes. Production install, signed updates and rollback, portable replacement and dependency audit remain open. |

Re-run the same workload on both sides when promoting a slice. Cross-platform (`darwin/arm64` and `win32/x64`), `100k` synthetic heavy-mail, process-tree RSS, and both native desktop `--smoke` runs (`morrow-desktop-windows` WebView2 and `morrow-desktop-macos` WKWebView post-`#1058`) are now recorded; remaining product performance acceptance needs matched real multi-account desktop profiles, identical interactive UI flows on both hosts, and full packaged release acceptance.

## Dual-OS Installed-Default Gate A–F Closure (2026-12-07, `NL-W3-2` Option A)

Both target platforms passed full installed-default `check-rust-installed-default.cjs` (`ok: true`, Gates A–F all `status: "pass"`) at both `10k` and `100k` scales prior to flipping `package.json` defaults on `rust` (`W3-4` / `W3-Flip`, approved by Maintainer Leo Ho on `2026-12-07` under `NL-W3-2` Option A; live real-account human OAuth consent was not exercised and remains a recorded limitation).

### 1. macOS ARM64 Installed-Default Receipt (`darwin/arm64`, `@86449b6d`)

- **Revision & timing**: `86449b6d9733cc1708ef3d78cd6b4f9be0c4af3e` (`2026-12-06T09:24:16.450Z` – `2026-12-06T09:25:47.694Z`), Mac mini ARM64, `dryCheck: false`.
- **Gate A (`pass`)**: `Morrow-Mail-arm64-mac.zip` (`16,397,138` bytes, SHA-256 `39e9e93ed745ebaa8f7697afd5db39ea92768a14e006043b2434a91c23cf3295`), `verifyReleaseMacos` `integrity: "verified"` / `platformTrust: "manual-review-required"`, `codesign: "adhoc-strict-verified"`, `459` Crate notices; Windows cross-check contracts `verified-empty-rt-version`.
- **Gate B (`pass`)**: `cleanHostMcpCutover: "passed"`, `cleanPathVerified: true`, `wkwebviewAndPdfOk: true`, `morrowMessageActivationOk: true`, `mailDbHashUnchanged: true` (`morrow-desktop-macos` + `morrow-mcp-native`).
- **Gate C Packaged Cold/Warm & Three-Tier Memory**:
  - `10k`: Cold `2,763.58 ms` (`108.13 MiB` peak RSS), Warm `2,653.95 ms` (`108.94 MiB` peak RSS) vs Electron `553.75 MiB`; `benchDesktop` native `loadMs: 852`, `templatesMs: 259`, `elapsedMs: 3,393.2 ms`, root `103,219,200` bytes (`98.44 MiB`), tree `110,002,176` bytes (`104.91 MiB`) vs Electron fresh `983 ms` (`217,956,352` main / `577,634,304` tree) and restart `672 ms` (`216,023,040` main / `575,275,008` tree); `zeroOrphanProcesses: true`.
  - `100k`: Cold `2,663.26 ms` (`108.17 MiB` peak RSS), Warm `2,648.92 ms` (`108.48 MiB` peak RSS) vs Electron `553.75 MiB`; `zeroOrphanProcesses: true`.
- **Gate D (`pass`)**: `3` -> `325` messages (`320` bulk verified), `2` replayed drafts, `2` scheduled rows preserved, `integrity: "ok"`, `legacyDpapiReadOnlyPreserved: true`, `rustLiveProfileSmoke: "passed (packaged morrow-desktop-macos --live-profile --smoke)"`.
- **Gate E (`pass`)**: `electronScriptsPreserved: true`, `upgradedProfileBackwardCompatible: true`.
- **Gate F (`pass`)**: `quiescenceGateVerified: true`, `updaterPolicyFaultSuite: "passed"`, `packedBundleRollback: "verified-on-packed-app-bundle"`.

### 2. Windows x64 Installed-Default Receipt (`win32/x64`, `windows-2022` Run `47671737251`, `@59a74a9e`)

- **Revision & timing**: `59a74a9eeba4d98361c5c1ec6de4cf9b7eb66e4d` (`2026-12-06T16:16:30.746Z` – `2026-12-06T16:33:20.416Z`), GitHub-hosted `windows-2022` x64 Run `47671737251`, `dryCheck: false`.
- **Gate A (`pass`)**: `Morrow-Mail-Setup.exe` (`15,462,372` bytes, `236` blockmap chunks, SHA-256 `329081719538d2c84075a0f157bfaf4a71bc2af8d2223fe02ca626c156335e73`, SHA-512 `UgrBKe/pW7VD6d2KTOsZElzi77C1egj2ToqGEMyS1qWSGuiArMElmCrVQArEiiGTT7PMUwfGQHnWxoxz2MEd9g==`), `Morrow-Mail.exe` (SHA-256 `f5c491ea029d22583e8f9a96c4427d40d605ab3f3dcb10acf9072ae3d8fbc321`), `1,342` installed entries, `515` Crate notices, `iconGroups: 1`, `missingWebView2ExitCode: 2`, `junctionUninstallRefused: true`, `cleanUninstallVerified: true`, `reinstalledForDownstreamGates: true`.
- **Gate B (`pass`)**: `cleanHostMcpCutover: "passed"`, `cleanPathVerified: true`, `webview2AndScriptDisabledPdfOk: true`, `singleInstanceLoopbackWakeupOk: true`, `portableProtocolPreserved: true`, `installedMcpLoopbackVerified: true`, `mailDbHashUnchanged: true`.
- **Gate C Packaged Cold/Warm & Three-Tier Memory (`win32-job-peak-commit+main-peak-ws+summed-ws-guardrail`)**:
  - `10k`: Cold `5,815.2 ms` (Peak Job Commit `229.14 MiB` / `240,275,456` bytes, Main Peak WS `31.15 MiB` / `32,661,504` bytes, Summed WS `558.4 MiB` / `585,527,296` bytes); Warm `5,736.12 ms` (Peak Job Commit `229.55 MiB` / `240,705,536` bytes, Main Peak WS `31.12 MiB` / `32,632,832` bytes, Summed WS `555.57 MiB` / `582,553,600` bytes); `benchDesktop` native `5,929.4 ms` (`33,329,152` root / `582,647,808` tree / `231,759,872` peakJobCommit) vs Electron fresh `2,196 ms` (`131,739,648` main / `437,039,104` tree) and restart `1,120 ms` (`130,772,992` main / `437,121,024` tree); vs Electron baselines `423.22 MiB` process-tree / `128.76 MiB` main, `summedWorkingSetCeilingMiB: 768`, `zeroOrphanProcesses: true`.
  - `100k`: Cold `6,364.3 ms` (Peak Job Commit `232.1 MiB` / `243,372,032` bytes, Main Peak WS `34.68 MiB` / `36,364,288` bytes, Summed WS `552.92 MiB` / `579,780,608` bytes); Warm `5,491.47 ms` (Peak Job Commit `232.71 MiB` / `244,011,008` bytes, Main Peak WS `31.12 MiB` / `32,632,832` bytes, Summed WS `553.73 MiB` / `580,628,480` bytes); `zeroOrphanProcesses: true`.
- **Gate D (`pass`)**: `3` -> `325` messages (`320` bulk verified), `2` replayed drafts, `2` scheduled rows preserved, `integrity: "ok"`, `legacyDpapiReadOnlyPreserved: true`, `realWindowsDpapiVerified: true`, `rustLiveProfileSmoke: "passed (installed Morrow Mail.exe --live-profile --smoke)"`.
- **Gate E (`pass`)**: `electronScriptsPreserved: true`, `upgradedProfileBackwardCompatible: true`, `electronLegacyDpapiCompatible: true`.
- **Gate F (`pass`)**: `quiescenceGateVerified: true`, `updaterPolicyFaultSuite: "passed"`, `packedBundleRollback: "verified-on-installed-windows-exe"`.

### 3. Dual-OS 12-Kernel SHA-256 Parity Table (`10k` and `100k`, 100% Identical Across macOS ARM64 & Windows x64)

| Kernel | `10k` SHA-256 (macOS `@86449b6d` == Windows Run `47671737251`) | `100k` SHA-256 (macOS `@86449b6d` == Windows Run `47671737251`) |
| --- | --- | --- |
| `mbox-scan` | `bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa` | `a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5` |
| `mbox-archive` | `bf11ae513f146b6ae13b07e71014d9923a6d63584f38f4c4fa1671df9b554dfa` | `a2d723b6bb141cd8221aed604be69261fcb66d10c87b614ae9f1c4541c9653a5` |
| `mbox-frame` | `0c5c5cedc1195705d8adce0ddf5e6e917111a132f35edaed0a2a2619a341fcd8` | `da96eb145157a3b92775d300401ecb65f48527a88fe1814b12c4f767d3ed007d` |
| `eml` | `a1886592e3bc33a6826159bf2980c213326126735c9cb6cde6a56c0eb2049205` | `001612f7be05415e3ec4862aa6e287dcad95133966be217f5d3e054995d479d7` |
| `mime` | `7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344` | `7b6984fb12a442f04820038cb4ea78068e8c6f87ed6f86baee1028e92dfa2344` |
| `mime-header` | `3d10f1a4f77d9704eec569894e845046b9cb0ea888c509bb1b17b5bc93dab2cf` | `cf91b2dd1f57508fe76ac4a7a9e86cce7ab1ad3f0c4f62734cbd1b4191559967` |
| `zip-crc32` | `1907a55a12ff8df9d2d27cf54032154cf880240884d1935c2fa3fe21c4b4faf3` | `19eb2eae4d1ebad1d8fc5a2a216200448b38e83b159ef788e27cc56932f5c38e` |
| `sqlite-fts` | `7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc` | `7db16197b32b864ab95575cf309faf6cc7b0dc3185327d69dbe06cc9aa92bfdc` |
| `sqlite-search` | `7a06b01add118b01def4f2f9aa0d81e23abc1ca71188831421fd0aeb97e51ef8` | `97711427a193c019d2136c0960211206b621322d7ebe738607dc6007b400eda3` |
| `morrowj1-replay` | `c065a9a56df7e4ffc62b2ad79ef00440fcd070ef6473f421d10400e52dfd8009` | `ce208972713d05b68075ad36edf456bc7eb49765c2f9fc6d62288818f7d13de8` |
| `timeline` | `47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb` | `47944c2c4514b0e2b00d47f7191ec82871b6b6fc27b5a084dd19d33ee815c2cb` |
| `ipc` | `a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0` | `a0e0e25d1ea5871cf5a479f7c66e87c0b852c8730e08ebd7df4f564113d9bda0` |
