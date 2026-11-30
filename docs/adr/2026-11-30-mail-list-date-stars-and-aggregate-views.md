# Mail-list dates, stars and aggregate views

The Date column keeps its saved column ID, width and chronological sort. It
displays the time for the current device calendar day and the date otherwise.
The full timestamp remains available in the time element. Outbox uses this
display for the scheduled timestamp and keeps scheduled send order. Layout
normalization discards obsolete Time entries and adds Star before the existing
columns when its position has never been saved.

Star uses a native button beside the message button, aligned to a reserved
column track. Optimistic state updates change the existing control without
moving keyboard focus. The Star column can be moved, resized or hidden
independently of the active sort.

One chip strip renders both scopes. Account chips keep their actual folder
IDs. All Account Mail Inbox keeps the existing Gmail All Mail and other
providers' Inbox scope. Sent and Drafts resolve the saved folder role per
account. Starred and Unread retain their existing cache and exclusion rules.
All five cross-account views use downloaded metadata and the existing bounded
pagination. Search and Outbox have their own controls.
