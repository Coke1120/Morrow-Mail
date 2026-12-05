use crate::{Error, Result};

/// The host determines whether the current async operation still holds admission.
pub fn admit(closed: bool, active_parent: bool) -> Result<()> {
    if closed && !active_parent {
        return Err(Error::new(
            "An update is preparing to restart. Try again after it finishes or is cancelled.",
        ));
    }
    Ok(())
}

pub fn begin_prepare(closed: bool, now_ms: f64, timeout_ms: Option<f64>) -> Result<f64> {
    if closed {
        return Err(Error::new("An update is already preparing to restart."));
    }
    Ok(now_ms + timeout_ms.unwrap_or(30_000.0))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Drain {
    Ready,
    Wait,
}

pub fn drain(pending: usize, now_ms: f64, deadline_ms: f64) -> Result<Drain> {
    if pending == 0 {
        return Ok(Drain::Ready);
    }
    if now_ms >= deadline_ms {
        return Err(Error::new("Mail or settings operations are still running. Update cancelled; retry when they finish."));
    }
    Ok(Drain::Wait)
}

pub fn renderer_can_prepare(window_available: bool, already_preparing: bool) -> Result<()> {
    if !window_available {
        return Err(Error::new(
            "The application window must be open to review the update.",
        ));
    }
    if already_preparing {
        return Err(Error::new("Update preparation is already in progress."));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RendererReply {
    Ignore,
    Approve,
}

/// Sender and main-frame equality come from the host IPC event. `approved` represents literal `true`.
pub fn renderer_reply(
    same_sender: bool,
    main_frame: bool,
    expected_nonce: &str,
    reply_nonce: Option<&str>,
    approved: bool,
) -> Result<RendererReply> {
    if !same_sender || !main_frame || reply_nonce != Some(expected_nonce) {
        return Ok(RendererReply::Ignore);
    }
    if !approved {
        return Err(Error::new(
            "Save or discard open drafts and settings, finish pending work, and retry the update.",
        ));
    }
    Ok(RendererReply::Approve)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_work_never_approves_at_deadline() {
        assert_eq!(drain(1, 99.0, 100.0), Ok(Drain::Wait));
        assert!(drain(1, 100.0, 100.0).is_err());
        assert_eq!(drain(0, 100.0, 100.0), Ok(Drain::Ready));
    }
}
