//! Gmail resume decisions for the in-memory state surrounding a durable write.

/// A query change or an expired history cursor requires cache verification.
/// An absent stored horizon differs from an explicitly unlimited horizon.
pub fn needs_rebootstrap(
    stored_horizon_days: Option<Option<u32>>,
    horizon_days: Option<u32>,
    provider_error_code: Option<&str>,
) -> bool {
    stored_horizon_days != Some(horizon_days) || provider_error_code == Some("history_expired")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageCheckpoint<'a> {
    Bootstrap {
        page_token: &'a str,
        complete: bool,
    },
    History {
        page_token: &'a str,
        history_id: &'a str,
    },
}

/// Once every offset has committed, calculate the resume position for the
/// page. The caller persists it and clears the pending page in one transaction.
pub fn finish_page<'a>(
    history: bool,
    committed: usize,
    total: usize,
    next_page_token: &'a str,
    prior_history_id: &'a str,
    page_history_id: &'a str,
) -> Option<PageCheckpoint<'a>> {
    if committed != total {
        return None;
    }
    if history {
        let history_id = if next_page_token.is_empty() && !page_history_id.is_empty() {
            page_history_id
        } else {
            prior_history_id
        };
        Some(PageCheckpoint::History {
            page_token: next_page_token,
            history_id,
        })
    } else {
        Some(PageCheckpoint::Bootstrap {
            page_token: next_page_token,
            complete: next_page_token.is_empty(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::finish_page;

    #[test]
    fn damaged_position_cannot_skip_a_history_page() {
        assert_eq!(finish_page(true, 2, 1, "", "100", "101"), None);
    }
}
