# Safe HTML in send previews and Outbox

Preview Send used the hidden plain-text composer field while the confirmed
payload contained HTML. Outbox retained that HTML but displayed a regex-derived
plain-text copy. Both lost lists, links, tables and signature formatting; some
queued HTML entities appeared verbatim. Outbox also hid attachment metadata.

The compose preview now paints the captured payload used by confirmation, rather
than the live editor or its plain-text cache. Metadata and attachment names come
from that same snapshot. Existing composition/session checks still refuse a
changed message; Cancel remains inert. Scheduled previews use the same path.

Both send-preview surfaces reuse `appendMessageBody` and its allowlist sanitizer.
HTML uses the existing mail layout and normal whitespace; genuine plain-text
fallbacks remain text nodes with preserved line breaks. Empty bodies are labelled.
Scripts, handlers, frames, active URLs and unsupported CSS are filtered without
weakening CSP or admitting unsanitized markup into the visible document.

Remote image, CSS-background and table-background URLs remain blocked even when
received-mail images or a reader's per-message permission are enabled. These
local previews previously made no remote-content requests; changing body layout
must not introduce tracking requests. A note explains blocked images. This change
adds no remote-content opt-in or stored permission. Embedded raster data images
remain supported; unresolved CID sources retain their safe fallback.

The renderer applies named HTML policies. Received mail can load remote images
and backgrounds only when its surface grants permission. Editable quotes use a
stylesheet expansion budget. Editor input, editor readback, saved Compose and
send previews all keep remote content blocked. Receipt PDF and Timeline printing
keep their independent sandboxed document pipelines.

Compose captures formatting from a detached copy of the editor. The outgoing
body uses fixed typography and spacing so the same HTML can be saved with a
draft or captured for confirmation. Hydration recognizes the marked top-level
wrapper by its DOM structure and base style, independent of attribute order,
and rebuilds its descendants through the sanitizer. Other provider markup is
sanitized as editor input. Reopened canonical drafts retain scoped class and ID
names without adding a prefix or another wrapper on every save.

Outbox keeps its scheduled-send ID, account, status, Undo and delivery boundary.
Opening or repainting a queued item neither sends it nor extends its delay.
Files display as names and sizes only. Mailbox attachment actions require a
`messages` identity and are not attached to a `scheduled_sends` ID. No new provider
or local-blob read path is introduced.

The sent quote remains the escaped plain-text quote already in the captured
payload. Showing the original rich source instead would misrepresent the send.
The sanitizer and recipient clients can render differently; this is a safe view
of the reviewed content, not a promise of pixel-identical delivery.

Validation uses actual renderer functions and HTML parsing with synthetic drafts
and queue rows: rich/plain/empty content, entities, quoted text, frozen metadata,
changed-message refusal, Cancel, send/schedule capture, queue status/account
changes, inert attachment metadata and filtering with received images enabled.
The Features tab and preview help are exercised against the rendered catalog.
Headless Chromium checks cover blocked external requests, keyboard scrolling,
light/dark themes and narrow widths. Native Electron, real providers, attachment
files and recipient-client rendering require separate validation.

Compose attachment review is advisory and local. It flags only supported,
explicit filenames in standalone present-tense attachment declarations in
the authored draft. It compares frozen attachment names as shown in Files
using case-sensitive, Unicode-normalized equality, never reads attachment
bytes, and makes no AI, provider, or IPC calls. It omits marked quotes and
signatures, stops at recognizable plain-text history boundaries, and skips
imported or resumed drafts when authored text cannot be reliably separated
from old body text. No warning is not a guarantee. The review never alters
the body, attachments, send authorization or scheduling. Findings are cleared
when the preview closes.
