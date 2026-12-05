# Record same-machine benchmarks and Rust migration parity

This baseline supports [#874](https://github.com/Coke1120/Morrow-Mail/issues/874) at [rust@ff4f819e321fc34580d4c64d906518c3a4003367](https://github.com/Coke1120/Morrow-Mail/commit/ff4f819e321fc34580d4c64d906518c3a4003367). It records the Electron startup path and the macOS Rust development fixture, plus paired Node/Rust outputs for completed slices. The [desktop bridge ADR](2026-12-04-rust-desktop-bridge.md) maps the full Electron channel census to its owners.

## Reproduce

Use a logged-in macOS arm64 session with Node 24 or newer, Cargo and the Xcode Command Line Tools. From the repository root:

```sh
npm ci
npx --no-install electron-builder install-app-deps
node scripts/bench-rust-baseline.cjs --smoke
node scripts/bench-rust-baseline.cjs
```

The smoke run uses one sample per pair and skips both desktop launches. The full run builds the pinned Cargo lockfiles in release mode, then takes three fresh process samples per pair and one run per desktop scenario. Build, synthetic fixture generation and output comparison occur outside the timed region. Filesystem caches are left in their ordinary state. JSON lines record elapsed milliseconds and macOS `/usr/bin/time -lp` maximum resident set in bytes, in that order, followed by desktop measurements. This RSS is the timed command's reported high-water mark. It does not sum concurrent RSS across an app's whole process tree. Both sides must match exactly over the comparison output, and its full SHA-256 is recorded. Fixtures use a private temporary directory and a disposable Electron profile with in-memory secrets. Benchmark output contains only sizes, timings, versions, hashes and fixed status messages.

| Workload | Full fixture and compared entry points |
| --- | --- |
| MBOX scan | 10,000 messages (1,130,000 bytes). The production `mbox-reader.entries` runs with JavaScript scanning or the opt-in `morrow-mbox-scan`. Compare every entry's offsets and raw SHA-256. |
| MBOX archive reader | The same MBOX goes through `mbox-reader.entries` and the `mbox-archive` parity executable. The latter takes precomputed LF offsets, so the Rust time includes JSON transport and excludes finding those offsets. |
| MBOX export framing | 4,400,000 bytes of synthetic bodies, including bare and already-quoted From lines. Compare the JavaScript quoting expression used in `mbox-export` and `morrow-mboxrd-frame`, including the helper's protocol prefix. |
| EML | A 110,074-byte message passes through `readEml` with JavaScript recognition or the opt-in `morrow-eml-header`. Compare the accepted original's SHA-256. |
| MIME | 262,144 Windows-1252 bytes, decoded with `mime-decoding.decode` and `morrow-mime-decode body windows-1252`. Compare decoded bytes and the loss flag. |
| ZIP CRC-32 | 16 entries × 1 MiB. The application's `zip-bytes.crc32` and the native framed checksum command return the same ordered little-endian CRCs. This measures checksums without compression. |
| SQLite FTS5 | 10,000 synthetic rows, 2,500 matches, 512 ordered row IDs returned. The same bound SQL and read-only database are used by Node's built-in SQLite and the production `morrow-cached-mail-page` SQL command. This measures an FTS5 read, separate from the product's search ranking, index maintenance and crash recovery. |
| Timeline AI | 128 Unicode text-splitting requests (1,708,673 JSON bytes). Compare `host/timeline/extract.splitText` and the Rust timeline parity executable. Providers and model inference are outside the run. |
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
