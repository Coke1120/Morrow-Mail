# Morrow Mail Roadmap

This roadmap records which proposals have landed and what remains under consideration. **Merged into `dev`** means integrated for development. For availability in the downloadable app, see the **Features** catalog for that version and the [published releases](https://github.com/Coke1120/Morrow-Mail/releases).

The original review covered 100 open issues at `dev@e5049c3` on 2 December 2026. The delivery check at [`dev@a887032`](https://github.com/Coke1120/Morrow-Mail/commit/a8870324d90b218ba86a9527099e7c7d82cbbb1b) verified all 37 issues across both waves. At that checkpoint, the latest published desktop release was [v1.0.6](https://github.com/Coke1120/Morrow-Mail/releases/tag/v1.0.6), which did not include either wave.

## Selection principles

Morrow Mail is a lightweight, local-first desktop mail client that protects user privacy. An Issue or PR is judged against these questions, in order:

1. **Everyday value.** Does it help a task people do routinely while reading, finding, writing, or sending mail? Frequent tasks rank above occasional conveniences.
2. **Safety.** Does it help prevent phishing, misdirected mail, or lost work? Changes that make a risk visible before the user acts rank higher.
3. **Weight and performance.** Bundled or downloaded heavy OCR or LLM models and new resident background processes are out of scope. Changes to persistent schema or to list, search and message-open performance, and substantial growth of `renderer/app.js`, require a clear benefit and before/after measurements.
4. **Reuse.** Does it extend an existing capability (for example the bundled PDF viewer, MIME parsing, or Preview Send checks) instead of adding a new subsystem?
5. **No duplication or fragmentation.** Is it already implemented, in progress, or a narrow slice of a broader topic? Duplicates are closed with a link to the existing feature, and closely related Issues are combined into one PR.

Out of scope unless the direction changes: contact-manager features, calendar-planning tools beyond safe event editing, developer-only inspection tools, and features that duplicate what the operating system or a default app already does well.

## Summary

| Batch | Issues | Status |
| --- | ---: | --- |
| Wave 1 | 15 | 15 completed and closed, with 9 PRs merged into `dev` |
| Wave 2 | 22 | 22 completed and closed, with 10 PRs merged into `dev` |
| Partially delivered | 3 | Existing subset retained. Remaining scope closed as not planned. |
| Later | 26 | Open for reconsideration when usage or evidence warrants it |
| Not a fit | 34 | Closed as not planned |

These five batches account for all 100 issues in the original review. At the delivery check, 74 were closed and 26 remained open.

## Wave 1

Wave 1 focused on safety and everyday tasks. The linked PRs record synthetic Electron validation, Features updates, and the relevant performance checks.

| Slice | Issues | Why it was selected | Size | Merged PR |
| --- | --- | --- | --- | --- |
| W1-1 | [#790](https://github.com/Coke1120/Morrow-Mail/issues/790), [#791](https://github.com/Coke1120/Morrow-Mail/issues/791) | A Reply-To that differs from From is a common phishing pattern: replying sends mail to an address the user never saw. Show the difference in the Reader header, with exact sent and received times in the same header detail. | S | [#822](https://github.com/Coke1120/Morrow-Mail/pull/822) |
| W1-2 | [#789](https://github.com/Coke1120/Morrow-Mail/issues/789) | A link label can point to a different domain. List each link's label, destination host, and full address before Copy or Open, reusing the presentation of the existing send-side link review. | S–M | [#824](https://github.com/Coke1120/Morrow-Mail/pull/824) |
| W1-3 | [#795](https://github.com/Coke1120/Morrow-Mail/issues/795) | Long threads repeat quoted history in every reply. Compose can already collapse quotes; the Reader cannot. Collapse clearly delimited quotes at display time without changing the message. | M | [#828](https://github.com/Coke1120/Morrow-Mail/pull/828) |
| W1-4 | [#777](https://github.com/Coke1120/Morrow-Mail/issues/777), [#778](https://github.com/Coke1120/Morrow-Mail/issues/778) | Compose lacks two basic editor actions: inserting and editing a labelled link, and clearing pasted font, size, and color styles while keeping meaningful structure. | S–M | [#826](https://github.com/Coke1120/Morrow-Mail/pull/826) |
| W1-5 | [#734](https://github.com/Coke1120/Morrow-Mail/issues/734), [#776](https://github.com/Coke1120/Morrow-Mail/issues/776) | Edited Reply All recipients are a common cause of misdirected mail. Preview Send shows which To and Cc entries changed and, optionally, recipients outside expected domains. Advisory only; it never blocks sending. | M | [#830](https://github.com/Coke1120/Morrow-Mail/pull/830) |
| W1-6 | [#757](https://github.com/Coke1120/Morrow-Mail/issues/757), [#758](https://github.com/Coke1120/Morrow-Mail/issues/758), [#759](https://github.com/Coke1120/Morrow-Mail/issues/759) | Long PDF attachments need page jump, find, and rotation. The bundled PDF viewer already supports these, so only controls are added. | M | [#823](https://github.com/Coke1120/Morrow-Mail/pull/823) |
| W1-7 | [#760](https://github.com/Coke1120/Morrow-Mail/issues/760), [#761](https://github.com/Coke1120/Morrow-Mail/issues/761) | Photos and screenshots need zoom and pan to read detail, and messages with several images need previous and next controls. | M | [#827](https://github.com/Coke1120/Morrow-Mail/pull/827) |
| W1-8 | [#765](https://github.com/Coke1120/Morrow-Mail/issues/765) | Messages forwarded as attachments currently need saving or importing before they can be read. Existing MIME parsing and sanitization can show them safely, with nested attachments listed but inert. | M | [#829](https://github.com/Coke1120/Morrow-Mail/pull/829) |
| W1-9 | [#766](https://github.com/Coke1120/Morrow-Mail/issues/766) | After saving an attachment, especially when the system renames it, users need a direct way to reveal the exact file that was written. | S | [#825](https://github.com/Coke1120/Morrow-Mail/pull/825) |

PR [#731](https://github.com/Coke1120/Morrow-Mail/pull/731) merged into `dev` on 2 December 2026 following maintainer approval. It adds attachment checks to Preview Send. Neither test scenario reached the 20% target. The handover scenario took 18.6% less time, and the data-pack check went from 2.3 ms to 32.6 ms. Draft PR [#729](https://github.com/Coke1120/Morrow-Mail/pull/729) (questions about an open email) remains open and on hold until the AI feature scope is decided. [Local Find](https://github.com/Coke1120/Morrow-Mail/pull/732) landed separately and searches only the text displayed in the Reader.

## Wave 2

Wave 2 extended search, triage, and local preferences. The linked search and list PRs include before-and-after measurements.

| Topic | Issues | Why it was selected | Merged PRs |
| --- | --- | --- | --- |
| Finding mail | [#741](https://github.com/Coke1120/Morrow-Mail/issues/741) (with [#742](https://github.com/Coke1120/Morrow-Mail/issues/742)), [#743](https://github.com/Coke1120/Morrow-Mail/issues/743), [#746](https://github.com/Coke1120/Morrow-Mail/issues/746) | Date-range and recipient search, a files-only filter, and revealing a search result in its folder are frequent retrieval tasks. | [#833](https://github.com/Coke1120/Morrow-Mail/pull/833), [#838](https://github.com/Coke1120/Morrow-Mail/pull/838) |
| Combined views | [#747](https://github.com/Coke1120/Morrow-Mail/issues/747) | Combined views across accounts need each row's mailbox and folder. | [#838](https://github.com/Coke1120/Morrow-Mail/pull/838) |
| Triage | [#753](https://github.com/Coke1120/Morrow-Mail/issues/753), [#755](https://github.com/Coke1120/Morrow-Mail/issues/755), [#756](https://github.com/Coke1120/Morrow-Mail/issues/756) | Recent move destinations, an opt-in keep-unread preference, and Next unread reduce repeated triage steps. | [#837](https://github.com/Coke1120/Morrow-Mail/pull/837) |
| Compose | [#737](https://github.com/Coke1120/Morrow-Mail/issues/737), [#773](https://github.com/Coke1120/Morrow-Mail/issues/773), [#786](https://github.com/Coke1120/Morrow-Mail/issues/786) | Reusing draft wording, moving recipients between fields, and choosing a time zone for scheduled mail. | [#832](https://github.com/Coke1120/Morrow-Mail/pull/832), [#839](https://github.com/Coke1120/Morrow-Mail/pull/839) |
| Preventing lost work | [#784](https://github.com/Coke1120/Morrow-Mail/issues/784), [#803](https://github.com/Coke1120/Morrow-Mail/issues/803) | Comparing a conflicting draft revision, and keeping the reading position when a message refreshes (reproduce first). | [#839](https://github.com/Coke1120/Morrow-Mail/pull/839), [#840](https://github.com/Coke1120/Morrow-Mail/pull/840) |
| Calendar safety | [#805](https://github.com/Coke1120/Morrow-Mail/issues/805), [#806](https://github.com/Coke1120/Morrow-Mail/issues/806) | Overlap warnings before saving an event, and jumping to a date. | [#834](https://github.com/Coke1120/Morrow-Mail/pull/834) |
| Reading comfort | [#792](https://github.com/Coke1120/Morrow-Mail/issues/792), [#793](https://github.com/Coke1120/Morrow-Mail/issues/793) | Readable line width and a high-contrast body option. | [#835](https://github.com/Coke1120/Morrow-Mail/pull/835) |
| Local data and portability | [#739](https://github.com/Coke1120/Morrow-Mail/issues/739), [#769](https://github.com/Coke1120/Morrow-Mail/issues/769), [#770](https://github.com/Coke1120/Morrow-Mail/issues/770), [#771](https://github.com/Coke1120/Morrow-Mail/issues/771), [#772](https://github.com/Coke1120/Morrow-Mail/issues/772) | Saved searches, retrying failed attachment saves, EML import, MBOX export, and a disk-space check before MBOX import. MBOX export has the highest value for a local-first client. | [#831](https://github.com/Coke1120/Morrow-Mail/pull/831), [#836](https://github.com/Coke1120/Morrow-Mail/pull/836), [#838](https://github.com/Coke1120/Morrow-Mail/pull/838), [#840](https://github.com/Coke1120/Morrow-Mail/pull/840) |

## Partially delivered

| Issue | Delivered | Remaining scope outside the current plan |
| --- | --- | --- |
| [#652](https://github.com/Coke1120/Morrow-Mail/issues/652) | [Reader checklist](https://github.com/Coke1120/Morrow-Mail/pull/707) | Show checklist progress beside the original message in Compose and measure both interrupted workflows. |
| [#673](https://github.com/Coke1120/Morrow-Mail/issues/673) | [Editable event from selected text](https://github.com/Coke1120/Morrow-Mail/pull/706) | Extract appointment details semantically and compare both booking workflows. |
| [#675](https://github.com/Coke1120/Morrow-Mail/issues/675) | [Translation review within one authored paragraph](https://github.com/Coke1120/Morrow-Mail/pull/709) | Cover broader draft selections and measure both translation workflows. |

## Later

These issues stay open while usage evidence, implementation cost, or an AI scope decision is pending.

- AI-assisted features, pending the AI feature scope decision: [#671](https://github.com/Coke1120/Morrow-Mail/issues/671), [#679](https://github.com/Coke1120/Morrow-Mail/issues/679), [#680](https://github.com/Coke1120/Morrow-Mail/issues/680), [#681](https://github.com/Coke1120/Morrow-Mail/issues/681), [#690](https://github.com/Coke1120/Morrow-Mail/issues/690) (manual renaming already exists in [#708](https://github.com/Coke1120/Morrow-Mail/pull/708)).
- Occasional conveniences: [#735](https://github.com/Coke1120/Morrow-Mail/issues/735), [#736](https://github.com/Coke1120/Morrow-Mail/issues/736), [#738](https://github.com/Coke1120/Morrow-Mail/issues/738), [#745](https://github.com/Coke1120/Morrow-Mail/issues/745) (adds search hot-path cost), [#748](https://github.com/Coke1120/Morrow-Mail/issues/748), [#749](https://github.com/Coke1120/Morrow-Mail/issues/749), [#751](https://github.com/Coke1120/Morrow-Mail/issues/751), [#752](https://github.com/Coke1120/Morrow-Mail/issues/752), [#774](https://github.com/Coke1120/Morrow-Mail/issues/774), [#779](https://github.com/Coke1120/Morrow-Mail/issues/779), [#781](https://github.com/Coke1120/Morrow-Mail/issues/781), [#796](https://github.com/Coke1120/Morrow-Mail/issues/796), [#807](https://github.com/Coke1120/Morrow-Mail/issues/807), [#810](https://github.com/Coke1120/Morrow-Mail/issues/810), [#814](https://github.com/Coke1120/Morrow-Mail/issues/814).
- Covered adequately by default apps for now: [#762](https://github.com/Coke1120/Morrow-Mail/issues/762) (CSV), [#763](https://github.com/Coke1120/Morrow-Mail/issues/763) (ZIP listing also has parsing risk).
- Not needed by current users yet: [#794](https://github.com/Coke1120/Morrow-Mail/issues/794) (right-to-left plain text).
- Sent follow-up extensions, pending usage of the existing reminders: [#817](https://github.com/Coke1120/Morrow-Mail/issues/817) (needs new persistence), [#818](https://github.com/Coke1120/Morrow-Mail/issues/818), [#819](https://github.com/Coke1120/Morrow-Mail/issues/819).

## Not a fit

| Area | Issues | Reason |
| --- | --- | --- |
| Contact manager | [#812](https://github.com/Coke1120/Morrow-Mail/issues/812), [#813](https://github.com/Coke1120/Morrow-Mail/issues/813), [#815](https://github.com/Coke1120/Morrow-Mail/issues/815), [#816](https://github.com/Coke1120/Morrow-Mail/issues/816) | Notes, vCards, address groups, and per-contact zones amount to a contacts module with new persistence. #816 overlaps Show local time. |
| Calendar planning | [#808](https://github.com/Coke1120/Morrow-Mail/issues/808), [#809](https://github.com/Coke1120/Morrow-Mail/issues/809), [#811](https://github.com/Coke1120/Morrow-Mail/issues/811), [#820](https://github.com/Coke1120/Morrow-Mail/issues/820) | Agenda, gap-finding, and day-plan tools belong in a calendar app. |
| Reader niche tools | [#797](https://github.com/Coke1120/Morrow-Mail/issues/797), [#798](https://github.com/Coke1120/Morrow-Mail/issues/798), [#799](https://github.com/Coke1120/Morrow-Mail/issues/799), [#800](https://github.com/Coke1120/Morrow-Mail/issues/800), [#801](https://github.com/Coke1120/Morrow-Mail/issues/801), [#802](https://github.com/Coke1120/Morrow-Mail/issues/802), [#804](https://github.com/Coke1120/Morrow-Mail/issues/804) | Low use and added Reader complexity. Remote images are already on for new profiles. |
| Compose niche tools | [#733](https://github.com/Coke1120/Morrow-Mail/issues/733), [#740](https://github.com/Coke1120/Morrow-Mail/issues/740), [#775](https://github.com/Coke1120/Morrow-Mail/issues/775), [#780](https://github.com/Coke1120/Morrow-Mail/issues/780), [#782](https://github.com/Coke1120/Morrow-Mail/issues/782), [#783](https://github.com/Coke1120/Morrow-Mail/issues/783), [#785](https://github.com/Coke1120/Morrow-Mail/issues/785) | Infrequent tasks; printing is covered by the receipt PDF and system features. |
| Scheduled mail extras | [#787](https://github.com/Coke1120/Morrow-Mail/issues/787), [#788](https://github.com/Coke1120/Morrow-Mail/issues/788) | Over-designed for current Send later usage. |
| Developer-oriented | [#744](https://github.com/Coke1120/Morrow-Mail/issues/744), [#750](https://github.com/Coke1120/Morrow-Mail/issues/750), [#754](https://github.com/Coke1120/Morrow-Mail/issues/754) | Message-ID lookup, hidden-selection lists, and cached-copy inspection serve few users. |
| Heavy attachment features | [#764](https://github.com/Coke1120/Morrow-Mail/issues/764), [#767](https://github.com/Coke1120/Morrow-Mail/issues/767), [#768](https://github.com/Coke1120/Morrow-Mail/issues/768) | Default apps already handle audio; manifests and offline retention add cache complexity. |
| AI or OS duplicates | [#678](https://github.com/Coke1120/Morrow-Mail/issues/678), [#682](https://github.com/Coke1120/Morrow-Mail/issues/682), [#683](https://github.com/Coke1120/Morrow-Mail/issues/683), [#685](https://github.com/Coke1120/Morrow-Mail/issues/685) | Unproven value with false-positive risk; read-aloud is provided by the operating system. |

## Keeping the backlog useful

- Open new feature Issues in small, deduplicated batches (about three to five per review round), and combine related ideas into one Issue before opening it.
- Revisit this roadmap after each wave merges, and move items between batches based on evidence rather than volume.
