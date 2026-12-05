use serde::Serialize;

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Receipt {
    NotAttempted,
    Superseded,
    Completed,
    Failed,
    Unknown,
}

pub fn before_publish(
    bot_update_closed: bool,
    batch_stopped: bool,
    newer_pending: bool,
) -> Option<Receipt> {
    if bot_update_closed || batch_stopped {
        Some(Receipt::NotAttempted)
    } else if newer_pending {
        Some(Receipt::Superseded)
    } else {
        None
    }
}

/// The caller must re-read the action after transport returns, since an
/// account removal or a newer generation can invalidate its receipt.
pub fn after_publish(
    action_exists: bool,
    newer_pending: bool,
    issued: bool,
    failed: bool,
) -> Option<Receipt> {
    if !action_exists {
        None
    } else if newer_pending {
        Some(Receipt::Superseded)
    } else if !issued {
        Some(Receipt::Failed)
    } else if failed {
        Some(Receipt::Unknown)
    } else {
        Some(Receipt::Completed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_cannot_retry_an_uncertain_write_or_revive_a_removed_action() {
        assert_eq!(
            after_publish(true, false, true, true),
            Some(Receipt::Unknown)
        );
        assert_eq!(after_publish(false, false, true, false), None);
        assert_eq!(
            before_publish(false, true, true),
            Some(Receipt::NotAttempted)
        );
    }
}
