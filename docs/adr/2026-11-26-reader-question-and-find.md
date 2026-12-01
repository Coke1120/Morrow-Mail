# Questions and local text search within the Reader

A Reader question starts with one complete downloaded message and one question.
Before sending, the panel names the source account, message, reviewed message
text (including attributed quoted text), and the saved AI destination and
model. Preparation reads the local cache and checks the saved AI connection. It
does not send data or fetch missing mail. Get answer sends only the question
and reviewed sections. No attachments, linked pages, other messages, or Agent
context are added. Requests are bounded to 16,000 serialized UTF-8 bytes and
use the same detailed transport as message Summary.

The host binds the review to the originating window, account, message
identity, body revision, presentation format and saved AI consent stamp.
Each review expires and permits one submission. A source or connection change,
cancellation, or loss of access retires it. Model text is displayed as text;
it cannot create HTML or executable links. Supporting passages must match
unique local spans in the reviewed body and the rendered original. Missing or
ambiguous evidence yields an unsupported result. Conflicting evidence is
shown without a definite answer. The user verifies the answer against the
message and can start another review.

Ctrl+F on Windows/Linux and Command+F on Mac are local Reader operations
independent of AI. The finder searches only the readable text of the current
message's selected HTML or plain-text view. It uses ranges and CSS highlights
so it does not rewrite email DOM or change the user's text selection. Closing,
changing messages, or replacing the body retires the finder and its marks.

See [reviewed Summary](2026-11-05-simple-reviewed-message-summary.md) and
[scoped AI permission](2026-11-06-scoped-ai-data-permission.md). A deterministic
synthetic Electron test exercises the Reader and its preload with a saved
loopback AI endpoint. It checks the outgoing fields, exact passage jump, target
changes and local Find. The test does not measure human verification time or
model accuracy.
