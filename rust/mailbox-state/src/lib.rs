#![forbid(unsafe_code)]
//! Pure policies over mailbox snapshots. The caller owns database lookups,
//! provider identity proofs, RFC mailbox parsing and native notification delivery.

pub mod actions;
pub mod followup;
pub mod ipc;
pub mod notifications;
pub mod receipts;
pub mod recipients;
pub mod virtual_folders;

pub use actions::{
    any_foreground_write_waiting, foreground_write_waiting_count, lock_mail_db_write,
    MailDbWriteGuard,
};

fn js_space(ch: char) -> bool {
    (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}'
}
