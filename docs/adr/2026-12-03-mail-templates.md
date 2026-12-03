# Manage reusable email templates per mailbox

## Interaction

A recurring message needs a recognizable name even when its outgoing subject changes. Give the active mailbox a **Templates** page. Its list shows template names, and selecting one previews its subject and formatted message. **New template** and **Edit** open the same editor with fields for the name, subject and body. Saving returns to the selected entry. Deleting asks for confirmation and identifies the template by name.

**Write email** opens a fresh Compose window in the template's mailbox with empty recipient and attachment fields. New-message Compose offers **Use template** for the current sender's mailbox. Select a template to see its actual subject and a short body excerpt before choosing **Replace subject and body**. Cancel and Escape preserve the current message. Editing a composed copy leaves the saved template available for the next message.

## Storage and composition

Store the template name, subject and supported rich-text body in the local mailbox database, keyed by mailbox and template ID. Reuse Compose's formatting, sanitization and signature handling so the result remains editable and has a single signature. Templates exclude images, signature blocks and reply quotes. Recipients, attachments and delivery state belong to the individual message. Keep ordinary draft reuse available independently.

## Acceptance

Using a synthetic mailbox, save a formatted template, restart, edit it, compose two independent messages from it, then delete it. Check keyboard navigation, cancel during an edit or replacement, switch mailboxes, and confirm that the original template and unrelated drafts retain their contents.
