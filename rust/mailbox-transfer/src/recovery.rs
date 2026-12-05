//! Receipt decisions after the host verifies identity, storage and provider evidence.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyPhase {
    Prepared,
    Unknown,
    Unverified,
    Verified,
    NotUploaded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyAction {
    Prepare,
    VerifyExisting,
    ReportUnknown,
}

impl CopyPhase {
    pub fn on_restart(self) -> Self {
        match self {
            Self::Prepared => Self::NotUploaded,
            Self::Unverified => Self::Unknown,
            phase => phase,
        }
    }

    pub fn action(receipt: Option<Self>, matching_destination: bool) -> CopyAction {
        match receipt {
            None | Some(Self::NotUploaded) => CopyAction::Prepare,
            Some(_) if matching_destination => CopyAction::VerifyExisting,
            Some(_) => CopyAction::ReportUnknown,
        }
    }
}

/// The host must still freshly verify the destination bytes and state before
/// authorizing source Trash, and recheck the same receipt around provider I/O.
pub fn require_verified_copy(
    phase: Option<CopyPhase>,
    receipt_matches: bool,
) -> Result<(), &'static str> {
    if phase != Some(CopyPhase::Verified) || !receipt_matches {
        return Err("copy_unverified");
    }
    Ok(())
}

pub fn copy_failure(
    submitted: bool,
    operation_issued: Option<bool>,
    gmail_import_rejected: bool,
) -> CopyPhase {
    if submitted && gmail_import_rejected || !submitted && operation_issued != Some(true) {
        CopyPhase::NotUploaded
    } else {
        CopyPhase::Unknown
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MovePhase {
    Prepared,
    SourceUnknown,
    SourceTrashed,
    NotTrashed,
}

impl MovePhase {
    pub fn on_restart(self) -> Self {
        match self {
            Self::Prepared => Self::NotTrashed,
            phase => phase,
        }
    }
}

pub const MAX_MOVE_ATTEMPTS: u32 = 1000;

pub fn valid_move_attempt(attempt: u32) -> bool {
    (1..=MAX_MOVE_ATTEMPTS).contains(&attempt)
}

/// Use after a fresh, explicit review proves the original source is outside Trash.
pub fn next_move_attempt(receipt: Option<(MovePhase, u32)>) -> Result<u32, &'static str> {
    match receipt {
        None => Ok(1),
        Some((_, attempt)) if !valid_move_attempt(attempt) => Err("move_recovery"),
        Some((MovePhase::SourceUnknown, _)) => Err("move_unknown"),
        Some((MovePhase::Prepared, _)) => Err("move_conflict"),
        Some((_, MAX_MOVE_ATTEMPTS)) => Err("move_recovery"),
        Some((_, attempt)) => Ok(attempt + 1),
    }
}

/// None means propagate the error without recording a different phase.
pub fn move_failure(
    submitted: bool,
    acknowledged: bool,
    operation_issued: Option<bool>,
) -> Option<MovePhase> {
    if !acknowledged && operation_issued == Some(false) {
        Some(MovePhase::NotTrashed)
    } else if submitted || acknowledged {
        Some(MovePhase::SourceUnknown)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderPhase {
    Pending,
    Paused,
    Running,
    Recoverable,
    Uncertain,
    Cancelled,
    Deleted,
    Restored,
    Created,
}

impl FolderPhase {
    pub fn on_restart(self) -> Option<(Self, &'static str)> {
        match self {
            Self::Pending => Some((Self::Paused, "restart")),
            Self::Running => Some((Self::Uncertain, "interrupted")),
            _ => None,
        }
    }

    pub fn on_failure(self, deletion_rejected: bool) -> Option<(Self, &'static str)> {
        match self {
            Self::Pending => Some((Self::Paused, "connection_or_folder_changed")),
            Self::Running if deletion_rejected => Some((Self::Paused, "provider_rejected")),
            Self::Running => Some((Self::Uncertain, "unconfirmed")),
            _ => None,
        }
    }

    pub fn allows_cancel(self, label_grace: bool) -> bool {
        label_grace && matches!(self, Self::Pending | Self::Paused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_receipts_never_authorize_another_upload_when_outcome_is_uncertain() {
        use CopyAction::*;
        use CopyPhase::*;
        for phase in [Prepared, Unknown, Unverified, Verified] {
            assert_eq!(CopyPhase::action(Some(phase), false), ReportUnknown);
            assert_eq!(CopyPhase::action(Some(phase), true), VerifyExisting);
        }
        assert_eq!(CopyPhase::action(Some(NotUploaded), false), Prepare);
        assert_eq!(copy_failure(true, Some(false), false), Unknown);
        assert_eq!(copy_failure(true, Some(false), true), NotUploaded);
    }

    #[test]
    fn move_retry_requires_a_known_outcome_and_a_valid_attempt() {
        use MovePhase::*;
        assert_eq!(
            next_move_attempt(Some((SourceUnknown, 1))),
            Err("move_unknown")
        );
        assert_eq!(next_move_attempt(Some((Prepared, 1))), Err("move_conflict"));
        assert_eq!(
            next_move_attempt(Some((NotTrashed, 0))),
            Err("move_recovery")
        );
        assert_eq!(next_move_attempt(Some((SourceTrashed, 999))), Ok(1000));
        assert_eq!(
            next_move_attempt(Some((SourceTrashed, 1000))),
            Err("move_recovery")
        );
        assert_eq!(move_failure(true, true, Some(false)), Some(SourceUnknown));
    }

    #[test]
    fn folder_failure_preserves_uncertainty_and_the_undo_boundary() {
        use FolderPhase::*;
        assert_eq!(Running.on_failure(false), Some((Uncertain, "unconfirmed")));
        assert_eq!(
            Running.on_failure(true),
            Some((Paused, "provider_rejected"))
        );
        assert!(Paused.allows_cancel(true));
        assert!(!Pending.allows_cancel(false));
        assert!(!Uncertain.allows_cancel(true));
    }
}
