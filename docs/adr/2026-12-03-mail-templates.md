# Manage reusable email templates per mailbox

## Proposed interaction

A recurring message needs a recognizable name even when its outgoing subject changes. Give the active mailbox a **Templates** page. Its list shows template names, and selecting one previews its subject and formatted message. **New template** and **Edit** open the same editor with fields for the name, subject and body. Saving returns to the selected entry. Deleting asks for confirmation and identifies the template by name.

**Use template** opens a fresh message in the template's mailbox, ready for the user to address and review. New-message Compose also offers **Use template**. If applying a template would replace authored text, the user can cancel and keep their work. Editing a composed copy leaves the saved template available for the next message.

## Storage and composition

Store the template name, subject and supported rich-text body locally with its mailbox identity. Reuse Compose's formatting, sanitization and signature handling so the result remains editable and has a single signature. Recipients, attachments and delivery state belong to the individual message. Keep ordinary draft reuse available independently.

## Acceptance

Using a synthetic mailbox, save a formatted template, restart, edit it, compose two independent messages from it, then delete it. Check keyboard navigation, cancel during an edit or replacement, switch mailboxes, and confirm that the original template and unrelated drafts retain their contents.
