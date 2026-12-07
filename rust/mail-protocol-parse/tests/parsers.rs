#![forbid(unsafe_code)]

use morrow_mail_protocol_parse::{dsn, list, sieve};

#[test]
fn dsn_evidence_requires_valid_addresses_and_message_ids() {
    assert!(dsn::mailbox("recipient+alerts@example.com"));
    assert!(!dsn::mailbox("recipient..alerts@example.com"));
    assert!(dsn::message_id("<2026+delivery@local>"));
    assert!(!dsn::message_id("<2026+delivery@local>\r\n"));
    assert!(matches!(
        dsn::from_report(b"truncated", false),
        dsn::Report::Partial { partial: true, .. }
    ));
    assert!(matches!(
        dsn::from_report(b"truncated", true),
        dsn::Report::Unclassified { .. }
    ));
}

#[test]
fn sieve_literal_is_byte_counted_and_cannot_end_a_response() {
    let wire = "{3+}\r\n外\r\nOK\r\nBYE\r\n".as_bytes();
    let response = sieve::parse_response(wire).unwrap();
    assert_eq!(response.lines, ["{3+}", "外", "", "OK"]);
    assert_eq!(&wire[response.consumed..], b"BYE\r\n");
    assert_eq!(
        sieve::parse_response(b"{4}\r\nOK\r\n"),
        Err(sieve::ResponseError::Incomplete)
    );
}

#[test]
fn list_metadata_and_dkim_header_eligibility_have_distinct_gates() {
    let headers = b"From: author@example.com\r\nList-Unsubscribe: <https://example.com/>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n";
    assert!(list::parse_headers(headers).one_click);
    assert_eq!(list::dkim_candidate(headers), None);
    let duplicate = [
        b"List-Unsubscribe: <https://example.org/>\r\n",
        headers.as_slice(),
    ]
    .concat();
    assert!(list::parse_headers(&duplicate).urls.is_empty());
}
