# Morrow Mail Roadmap

This roadmap records how open Issues are prioritized for pull requests. It is a planning document: items listed here are **proposals, not shipped behavior**. The **Features** catalog in the app and the release notes describe what is available.

Baseline for this review: `dev` at `e5049c3` (2026-12-02), 100 open Issues. Each Issue was read in full and checked against the Features manifests in `renderer/features/` and the `dev` source for existing or partial implementations.

## Selection principles

Morrow Mail is a lightweight, local-first desktop mail client that protects user privacy. An Issue or PR is judged against these questions, in order:

1. **Everyday value.** Does it help a task people do routinely while reading, finding, writing, or sending mail? Frequent tasks rank above occasional conveniences.
2. **Safety.** Does it help prevent phishing, misdirected mail, or lost work? Changes that make a risk visible before the user acts rank higher.
3. **Weight and performance.** Bundled or downloaded heavy OCR or LLM models and new resident background processes are out of scope. Changes to persistent schema or to list, search and message-open performance, and substantial growth of `renderer/app.js`, require a clear benefit and before/after measurements.
4. **Reuse.** Does it extend an existing capability (for example the bundled PDF viewer, MIME parsing, or Preview Send checks) instead of adding a new subsystem?
5. **No duplication or fragmentation.** Is it already implemented, in progress, or a narrow slice of a broader topic? Duplicates are closed with a link to the existing feature, and closely related Issues are combined into one PR.

Out of scope unless the direction changes: contact-manager features, calendar-planning tools beyond safe event editing, developer-only inspection tools, and features that duplicate what the operating system or a default app already does well.

## Summary

| Batch | Issues | Meaning |
| --- | ---: | --- |
| Wave 1 | 15 (9 PRs) | Start now: safety or everyday value, small change surface, no new persistent schema |
| Wave 2 | 22 | Worth doing after Wave 1 merges |
| Partially delivered | 3 | Keep the shipped subset. The remaining work is outside the current plan. |
| Later | 26 | Valid, but low frequency or needs evidence first |
| Not a fit | 34 | Close: outside the product's lightweight scope |

The five batches account for all 100 Issues in the baseline. The closure decision covers 37 Issues: 34 outside scope and the remaining work on 3 partially delivered proposals.

## Wave 1

Wave 1 PRs work in separate areas so they can be developed in parallel. Each PR needs synthetic Electron validation, an updated Features manifest where behavior is user-facing, and evidence that list and message-open performance has not regressed.

| PR | Issues | Why it is needed | Size |
| --- | --- | --- | --- |
| W1-1 | [#790](https://github.com/Coke1120/Morrow-Mail/issues/790), [#791](https://github.com/Coke1120/Morrow-Mail/issues/791) | A Reply-To that differs from From is a common phishing pattern: replying sends mail to an address the user never saw. Show the difference in the Reader header, with exact sent and received times in the same header detail. | S |
| W1-2 | [#789](https://github.com/Coke1120/Morrow-Mail/issues/789) | A link label can point to a different domain. List each link's label, destination host, and full address before Copy or Open, reusing the presentation of the existing send-side link review. | S–M |
| W1-3 | [#795](https://github.com/Coke1120/Morrow-Mail/issues/795) | Long threads repeat quoted history in every reply. Compose can already collapse quotes; the Reader cannot. Collapse clearly delimited quotes at display time without changing the message. | M |
| W1-4 | [#777](https://github.com/Coke1120/Morrow-Mail/issues/777), [#778](https://github.com/Coke1120/Morrow-Mail/issues/778) | Compose lacks two basic editor actions: inserting and editing a labelled link, and clearing pasted font, size, and color styles while keeping meaningful structure. | S–M |
| W1-5 | [#734](https://github.com/Coke1120/Morrow-Mail/issues/734), [#776](https://github.com/Coke1120/Morrow-Mail/issues/776) | Edited Reply All recipients are a common cause of misdirected mail. Preview Send shows which To and Cc entries changed and, optionally, recipients outside expected domains. Advisory only; it never blocks sending. | M |
| W1-6 | [#757](https://github.com/Coke1120/Morrow-Mail/issues/757), [#758](https://github.com/Coke1120/Morrow-Mail/issues/758), [#759](https://github.com/Coke1120/Morrow-Mail/issues/759) | Long PDF attachments need page jump, find, and rotation. The bundled PDF viewer already supports these, so only controls are added. | M |
| W1-7 | [#760](https://github.com/Coke1120/Morrow-Mail/issues/760), [#761](https://github.com/Coke1120/Morrow-Mail/issues/761) | Photos and screenshots need zoom and pan to read detail, and messages with several images need previous and next controls. | M |
| W1-8 | [#765](https://github.com/Coke1120/Morrow-Mail/issues/765) | Messages forwarded as attachments currently need saving or importing before they can be read. Existing MIME parsing and sanitization can show them safely, with nested attachments listed but inert. | M |
| W1-9 | [#766](https://github.com/Coke1120/Morrow-Mail/issues/766) | After saving an attachment, especially when the system renames it, users need a direct way to reveal the exact file that was written. | S |

PR [#731](https://github.com/Coke1120/Morrow-Mail/pull/731) merged into `dev` on 2 December 2026 following maintainer approval. It adds attachment checks to Preview Send. Neither test scenario reached the 20% target. The handover scenario took 18.6% less time, and the data-pack check went from 2.3 ms to 32.6 ms. Draft PR [#729](https://github.com/Coke1120/Morrow-Mail/pull/729) (questions about an open email) is a large AI feature and is on hold until the AI feature scope is decided.

## Wave 2

These Issues have real value but either touch the recently optimized search and list paths, add small local preferences, or share files with Wave 1. Search and list changes need before/after benchmarks.

| Topic | Issues | Why it is needed |
| --- | --- | --- |
| Finding mail | [#741](https://github.com/Coke1120/Morrow-Mail/issues/741) (with [#742](https://github.com/Coke1120/Morrow-Mail/issues/742)), [#743](https://github.com/Coke1120/Morrow-Mail/issues/743), [#746](https://github.com/Coke1120/Morrow-Mail/issues/746) | Date-range and recipient search, a files-only filter, and revealing a search result in its folder are frequent retrieval tasks. |
| Combined views | [#747](https://github.com/Coke1120/Morrow-Mail/issues/747) | Combined views across accounts need each row's mailbox and folder. |
| Triage | [#753](https://github.com/Coke1120/Morrow-Mail/issues/753), [#755](https://github.com/Coke1120/Morrow-Mail/issues/755), [#756](https://github.com/Coke1120/Morrow-Mail/issues/756) | Recent move destinations, an opt-in keep-unread preference, and Next unread reduce repeated triage steps. |
| Compose | [#737](https://github.com/Coke1120/Morrow-Mail/issues/737), [#773](https://github.com/Coke1120/Morrow-Mail/issues/773), [#786](https://github.com/Coke1120/Morrow-Mail/issues/786) | Reusing draft wording, moving recipients between fields, and choosing a time zone for scheduled mail. |
| Preventing lost work | [#784](https://github.com/Coke1120/Morrow-Mail/issues/784), [#803](https://github.com/Coke1120/Morrow-Mail/issues/803) | Comparing a conflicting draft revision, and keeping the reading position when a message refreshes (reproduce first). |
| Calendar safety | [#805](https://github.com/Coke1120/Morrow-Mail/issues/805), [#806](https://github.com/Coke1120/Morrow-Mail/issues/806) | Overlap warnings before saving an event, and jumping to a date. |
| Reading comfort | [#792](https://github.com/Coke1120/Morrow-Mail/issues/792), [#793](https://github.com/Coke1120/Morrow-Mail/issues/793) | Readable line width and a high-contrast body option. |
| Local data and portability | [#739](https://github.com/Coke1120/Morrow-Mail/issues/739), [#769](https://github.com/Coke1120/Morrow-Mail/issues/769), [#770](https://github.com/Coke1120/Morrow-Mail/issues/770), [#771](https://github.com/Coke1120/Morrow-Mail/issues/771), [#772](https://github.com/Coke1120/Morrow-Mail/issues/772) | Saved searches, retrying failed attachment saves, EML import, MBOX export, and a disk-space check before MBOX import. MBOX export has the highest value for a local-first client. |

## Partially delivered

| Issue | Delivered | Remaining scope outside the current plan |
| --- | --- | --- |
| [#652](https://github.com/Coke1120/Morrow-Mail/issues/652) | [Reader checklist](https://github.com/Coke1120/Morrow-Mail/pull/707) | Show checklist progress beside the original message in Compose and measure both interrupted workflows. |
| [#673](https://github.com/Coke1120/Morrow-Mail/issues/673) | [Editable event from selected text](https://github.com/Coke1120/Morrow-Mail/pull/706) | Extract appointment details semantically and compare both booking workflows. |
| [#675](https://github.com/Coke1120/Morrow-Mail/issues/675) | [Translation review within one authored paragraph](https://github.com/Coke1120/Morrow-Mail/pull/709) | Cover broader draft selections and measure both translation workflows. |

## Later

Valid ideas without evidence of frequent use yet, or with costs that currently outweigh the benefit.

- AI-assisted features, pending the AI feature scope decision: [#671](https://github.com/Coke1120/Morrow-Mail/issues/671), [#679](https://github.com/Coke1120/Morrow-Mail/issues/679), [#680](https://github.com/Coke1120/Morrow-Mail/issues/680), [#681](https://github.com/Coke1120/Morrow-Mail/issues/681), [#690](https://github.com/Coke1120/Morrow-Mail/issues/690).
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
