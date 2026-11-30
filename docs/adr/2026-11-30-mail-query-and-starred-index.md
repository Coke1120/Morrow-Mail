# Limit local mail query projections and retain the existing Starred indexes

## Decision

Local search first materializes a bounded page of message IDs and ordering keys.
The weighted AND/prefix search still groups all eligible postings and breaks
relevance ties by date and ID. Explicit column sorts compute only the keys they
use and retain the existing collation and tie-breaking. The final lookup fetches
metadata for the selected IDs. The local-search IPC uses the body-free projection.

A multi-mailbox offset request takes bounded, ordered keys from each mailbox,
applies the global offset and limit, and then fetches the selected messages.
Counts still use the resolved mailbox scope. The direct first-page and date
cursor SQL use the existing indexed ranges. Draft recipient ordering uses the
same parsed recipient and case-insensitive sort in both stages.

Keep the existing Starred indexes. The date-first partial index improved sparse
All Starred reads, but the benchmark showed a higher median for durable flag
updates. It did not satisfy the flag-update gate.

## Evidence

A synthetic 40,000-message store used four accounts with distinct saved mailbox
paths, tied date keys and 314 starred messages. Baseline `d9334ef` and the final
query code returned identical ordered payloads in all 17 cases, including
Unicode AND search and Drafts recipient sorting and filtering. Warm p50 values
are in milliseconds. Host samples include the actual cache or search IPC
handler, and SQL samples include statement preparation and row retrieval.

| Workload | Host before → after | SQL before → after |
| --- | ---: | ---: |
| Common prefix, 100 returned | 33.97 → 32.07 | 33.58 → 31.48 |
| Selective prefix, 40 returned | 0.43 → 0.40 | 0.15 → 0.16 |
| Broad prefix, explicit subject order | 30.47 → 28.27 | 30.51 → 27.70 |
| All Sent, first 200 | 2.80 → 2.78 | 1.42 → 1.47 |
| All Sent, offset 4,800 | 15.67 → 3.17 | 13.76 → 1.78 |
| All Sent, cursor at 4,800 | 2.77 → 2.71 | 1.43 → 1.46 |
| All Drafts, recipient order, offset 800 | 6.48 → 3.68 | 5.04 → 2.13 |

`EXPLAIN QUERY PLAN` showed the same indexed posting ranges and grouping for
ranked search, followed by a materialized page and primary-key retrieval.
All Sent's offset branches moved from non-covering reads to covering scans
of the existing folder/date/ID index, with primary-key retrieval after the
global limit. The first-page and cursor statements matched the baseline.
Alternating both statements on the same store for 40 warm pairs gave SQL
p50 of 33.84 → 31.26 ms for the common prefix, 0.15 → 0.16 ms for the
selective prefix, and 13.74 → 1.86 ms for the All Sent deep offset.

The Starred experiment alternated the existing schema with a
`(list_sort_ts DESC, id DESC) WHERE starred = 1` index in the same synthetic
store. Sparse All Starred SQL p50 fell from 3.58–3.69 ms to 0.29–0.30 ms.
`dbstat` reported 16 KiB for the new index. In rollback-only SQL batches of
100 flag updates, star p50 rose from 0.91 to 0.98 ms and unstar p50 from 1.93
to 2.02 ms. In 800 timed pairs of actual journaled flag updates, the median
rose from 4.17 to 4.58 ms, with a 0.34 ms median paired increase. Both
variants wrote 237,617 bytes and issued 850 update fsyncs, including warmup.
Reopening either variant wrote zero bytes. An upgrade from the old schema
added one index and the following reopen had identical `sqlite_master` index
entries.

These measurements used Node 26.13.1 and SQLite 3.53.2 on a shared Apple M4
host with synthetic profiles. The runtime and persistence suites cover query
parity, verified search admission, durable recovery and idempotent reopening.
