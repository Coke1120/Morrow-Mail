#![forbid(unsafe_code)]

//! Pure decisions for reviewed transfers and folder changes. The caller owns
//! provider I/O, identity proofs, durable compare-and-set and review lifetimes.

pub mod ipc;
pub mod ops;
pub mod recovery;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    Copy,
    Move,
}

pub struct Item<'a> {
    pub email_id: &'a str,
    pub account_id: &'a str,
}

pub fn validate_review(
    transfer: Transfer,
    items: &[Item<'_>],
    mode: Option<&str>,
) -> Result<(), &'static str> {
    use std::collections::HashSet;
    let (limit, review, expected, wrong_mode) = match transfer {
        Transfer::Copy => ("copy_limit", "copy_review", "copy", "unsupported"),
        Transfer::Move => ("move_limit", "move_review", "move", "move_review"),
    };
    if !(1..=50).contains(&items.len()) {
        return Err(limit);
    }
    let mut ids = HashSet::new();
    for item in items {
        if item.email_id.is_empty()
            || item.account_id.is_empty()
            || transfer == Transfer::Move && utf16_len(item.email_id) > 200
            || !ids.insert(item.email_id)
        {
            return Err(review);
        }
    }
    if mode.is_some_and(|mode| !mode.is_empty() && mode != expected) {
        return Err(wrong_mode);
    }
    Ok(())
}

/// Validate the receiving mailbox before evaluating any source.
pub fn check_destination(is_local: bool, owner_matches: bool) -> Result<(), &'static str> {
    if is_local {
        return Err("copy_unsupported");
    }
    if !owner_matches {
        return Err("copy_conflict");
    }
    Ok(())
}

/// Validate that a connected mailbox transport supports verified cross-mailbox Copy.
pub fn check_copy_transport(transport: &str) -> Result<(), &'static str> {
    if matches!(transport, "gmail_api" | "imap") {
        Ok(())
    } else {
        Err("copy_unsupported")
    }
}

/// Validate the receiving mailbox, ownership, and transport before evaluating any source.
pub fn check_destination_with_transport(
    is_local: bool,
    owner_matches: bool,
    transport: &str,
) -> Result<(), &'static str> {
    check_destination(is_local, owner_matches)?;
    check_copy_transport(transport)
}

pub enum Uid<'a> {
    Number(f64),
    Decimal(&'a str),
    Missing,
}

impl Uid<'_> {
    pub fn is_confirmed(self) -> bool {
        match self {
            Self::Number(value) => {
                value.fract() == 0.0 && (1.0..=f64::from(u32::MAX)).contains(&value)
            }
            Self::Decimal(value) => {
                value
                    .as_bytes()
                    .first()
                    .is_some_and(|first| matches!(first, b'1'..=b'9'))
                    && value.bytes().all(|byte| byte.is_ascii_digit())
                    && value.parse::<u32>().is_ok()
            }
            Self::Missing => false,
        }
    }
}

pub fn check_source(
    source_account: &str,
    destination_account: &str,
    owner_and_folder_match: bool,
    local: bool,
    draft: bool,
    confirmed_server_identity: bool,
    same_server_mailbox: bool,
) -> Result<(), &'static str> {
    if source_account == destination_account {
        return Err("copy_unsupported");
    }
    if !owner_and_folder_match || (local && draft) {
        return Err("copy_conflict");
    }
    if !local && (draft || !confirmed_server_identity || same_server_mailbox) {
        return Err("copy_unsupported");
    }
    Ok(())
}

pub fn check_move_source(
    local: bool,
    profile: &str,
    auth: &str,
    transport: &str,
) -> Result<(), &'static str> {
    if local || profile != "gmail" || auth != "oauth2" || transport != "gmail_api" {
        return Err("move_unsupported");
    }
    Ok(())
}

/// Validates whether a remote source mailbox supports cross-mailbox Move (Gmail API single-label
/// removal or IMAP RFC 6851 UID MOVE). Local Folders sources remain Copy-only for connected targets.
pub fn check_remote_move_source(
    local: bool,
    profile: &str,
    auth: &str,
    transport: &str,
) -> Result<&'static str, &'static str> {
    if local {
        return Err("move_unsupported");
    }
    if profile == "gmail" && auth == "oauth2" && transport == "gmail_api" {
        return Ok("gmail_api");
    }
    if transport == "imap" {
        return Ok("imap");
    }
    Err("move_unsupported")
}

pub fn check_folder_receipt_owner(
    operation_account: Option<&str>,
    requested_account: &str,
) -> Result<(), &'static str> {
    if operation_account != Some(requested_account) {
        return Err("conflict");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Gmail,
    Imap,
}

pub struct Folder<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub kind: &'a str,
    pub well_known: &'a str,
    pub selectable: Option<bool>,
    pub read_only: bool,
    pub editable: bool,
}

pub fn destination_permission(folder: &Folder<'_>, backend: Backend) -> &'static str {
    if folder.selectable != Some(true) {
        "This is a folder container, not a selectable destination."
    } else if folder.read_only && !(backend == Backend::Gmail && folder.id == "INBOX") {
        "This destination is read-only or protected by the provider."
    } else if matches!(
        folder.well_known.to_lowercase().as_str(),
        "drafts"
            | "deleteditems"
            | "trash"
            | "junkemail"
            | "spam"
            | "starred"
            | "unread"
            | "all"
            | "important"
    ) {
        "Choose an ordinary destination folder instead of Drafts, Trash, Junk or a virtual view."
    } else if backend == Backend::Gmail && folder.kind != "user" && folder.id != "INBOX" {
        "Choose a Gmail user label or Inbox. Other system labels are unavailable for imported Copy."
    } else {
        ""
    }
}

pub fn protected_folder(folder: Option<&Folder<'_>>) -> bool {
    folder.is_none_or(|folder| {
        !folder.well_known.is_empty()
            || matches!(folder.kind, "virtual" | "system")
            || folder.id.to_uppercase() == "INBOX"
            || folder.read_only
            || folder.selectable == Some(false)
    })
}

pub fn folder_creation_allowed(
    backend: Backend,
    delimiter: &str,
    parent: Option<&Folder<'_>>,
    no_inferiors: bool,
) -> bool {
    !delimiter.is_empty()
        && parent.is_none_or(|parent| {
            !parent.read_only
                && !no_inferiors
                && (backend != Backend::Gmail || parent.kind == "user" && parent.editable)
        })
}

/// Returns the reason the host uses to block a new folder deletion review.
pub fn folder_delete_block(
    folder: &Folder<'_>,
    backend: Backend,
    gmail_imap: bool,
    active_recovery: bool,
    mail_write_pending: bool,
) -> Option<&'static str> {
    if protected_folder(Some(folder)) {
        Some("System, virtual, read-only and non-selectable folders are protected.")
    } else if backend != Backend::Gmail {
        Some(if gmail_imap {
            "Gmail IMAP uses labels. Recoverable label deletion requires a Gmail API mailbox; no generic folder delete is available."
        } else {
            "Folder deletion is unavailable until moving the folder and its mail to Trash and restoring the same folder can be verified for this server. No irreversible delete is available."
        })
    } else if folder.kind != "user" || !folder.editable {
        Some("Only a verified Gmail user label can be deleted.")
    } else if active_recovery {
        Some("This label already has a pending or uncertain folder action. Review its saved status before another deletion.")
    } else if mail_write_pending {
        Some("Finish pending mail writes and draft edits before deleting a label.")
    } else {
        None
    }
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

pub fn folder_name<'a>(input: &'a str, delimiter: &str) -> Result<&'a str, &'static str> {
    // ECMAScript TrimString includes BOM and excludes NEL (U+0085).
    let name = input.trim_matches(|ch| {
        matches!(ch, '\u{0009}'..='\u{000d}' | ' ' | '\u{00a0}' | '\u{1680}'
            | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}'
            | '\u{205f}' | '\u{3000}' | '\u{feff}')
    });
    if name.is_empty()
        || utf16_len(name) > 200
        || name.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
        || delimiter.is_empty()
        || name.contains(delimiter)
        || name.to_uppercase() == "INBOX"
    {
        return Err("unsupported");
    }
    Ok(name)
}

pub fn folder_target<'a>(
    input: &str,
    delimiter: &str,
    backend: Backend,
    parent: Option<&Folder<'_>>,
    existing: impl IntoIterator<Item = &'a Folder<'a>>,
) -> Result<String, &'static str> {
    let name = folder_name(input, delimiter)?;
    fn key<'a>(folder: &Folder<'a>, backend: Backend) -> &'a str {
        match backend {
            Backend::Gmail => folder.name,
            Backend::Imap => folder.id,
        }
    }
    let target = match parent {
        Some(parent) => format!("{}{delimiter}{name}", key(parent, backend)),
        None => name.to_owned(),
    };
    let folded = target.to_lowercase();
    if utf16_len(&target) > 4096
        || existing
            .into_iter()
            .any(|folder| key(folder, backend).to_lowercase() == folded)
    {
        return Err("conflict");
    }
    Ok(target)
}
