# Record same-machine benchmarks and Rust migration parity

This baseline supports [#874](https://github.com/Coke1120/Morrow-Mail/issues/874) at [rust@ff4f819e321fc34580d4c64d906518c3a4003367](https://github.com/Coke1120/Morrow-Mail/commit/ff4f819e321fc34580d4c64d906518c3a4003367). It records the Electron startup path and the macOS Rust development fixture, plus paired Node/Rust outputs for completed slices. The [desktop bridge ADR](2026-12-04-rust-desktop-bridge.md) maps the full Electron channel census to its owners.

## Reproduce

Use a logged-in macOS arm64 session with Node 24 or newer, Cargo and the Xcode Command Line Tools. From the repository root:

```sh
npm ci
npx --no-install electron-builder install-app-deps
node scripts/bench-rust-baseline.cjs --smoke
node scripts/bench-rust-baseline.cjs
node scripts/bench-rust-baseline.cjs --scale 100k
```

The smoke run uses one sample per pair and skips both desktop launches. `--scale 100k` scales the synthetic mail fixtures to 100,000 messages/rows, takes three fresh process samples per pair, and skips graphical desktop launches. The default full run builds the pinned Cargo lockfiles in release mode, then takes three fresh process samples per pair and one run per desktop scenario. Build, synthetic fixture generation and output comparison occur outside the timed region. Filesystem caches are left in their ordinary state. JSON lines record elapsed milliseconds and macOS `/usr/bin/time -lp` maximum resident set in bytes, in that order, followed by desktop measurements in the default full run. This RSS is the timed command's reported high-water mark. It does not sum concurrent RSS across an app's whole process tree. Both sides must match exactly over the comparison output, and its full SHA-256 is recorded. Fixtures use a private temporary directory and a disposable Electron profile with in-memory secrets. Benchmark output contains only sizes, timings, versions, hashes and fixed status messages.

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

Re-run the same workload on both sides when promoting a slice. Product performance acceptance still needs matched desktop profiles, the same UI action on both hosts, complete process-tree memory, representative mailbox operations and a Windows run.
