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
fn sieve_terminal_responses_accept_literals_and_preserve_pipelined_tail() {
    for (wire, expected_lines, expected_tail) in [
        (
            b"NO {5}\r\nerror\r\n".as_slice(),
            vec!["NO {5}", "error"],
            b"".as_slice(),
        ),
        (
            b"OK (WARNINGS) {2}\r\nhi\r\n".as_slice(),
            vec!["OK (WARNINGS) {2}", "hi"],
            b"".as_slice(),
        ),
        (
            b"BYE {3}\r\nbye\r\nOK\r\n".as_slice(),
            vec!["BYE {3}", "bye"],
            b"OK\r\n".as_slice(),
        ),
        (
            b"NO {0}\r\n\r\n".as_slice(),
            vec!["NO {0}", ""],
            b"".as_slice(),
        ),
        (
            "\"SIEVE\" \"vacation\"\r\n{3+}\r\n外\r\nOK (WARNINGS) {2+}\r\nhi\r\nBYE\r\n"
                .as_bytes(),
            vec![
                "\"SIEVE\" \"vacation\"",
                "{3+}",
                "外",
                "",
                "OK (WARNINGS) {2+}",
                "hi",
            ],
            b"BYE\r\n".as_slice(),
        ),
    ] {
        let response = sieve::parse_response(wire).unwrap();
        assert_eq!(response.lines, expected_lines);
        assert_eq!(&wire[response.consumed..], expected_tail);
    }

    for truncated in [
        b"NO {5}\r\nerr".as_slice(),
        b"NO {5}\r\nerror".as_slice(),
        b"NO {5}\r\nerror\r".as_slice(),
        b"NO {0}\r\n".as_slice(),
    ] {
        assert_eq!(
            sieve::parse_response(truncated),
            Err(sieve::ResponseError::Incomplete)
        );
    }
    for malformed in [
        b"NO {5}\r\nerror\n".as_slice(),
        b"NO {5}\r\nerrorXYZ\r\n".as_slice(),
    ] {
        assert_eq!(
            sieve::parse_response(malformed),
            Err(sieve::ResponseError::InvalidResponse)
        );
    }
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

#[test]
fn list_loopback_allows_ipv6_bracketed_host_and_rejects_non_loopback_http() {
    let ipv6_headers = b"From: author@example.com\r\nList-Unsubscribe: <http://[::1]:8080/unsub?t=1>, <mailto:leave@example.com>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n";
    let meta = list::parse_headers_with_loopback(ipv6_headers, true);
    assert_eq!(
        meta.urls,
        vec!["http://[::1]:8080/unsub?t=1", "mailto:leave@example.com"]
    );
    assert!(meta.one_click);
    assert_eq!(
        list::project_action(&meta.urls, meta.one_click, true),
        Some(("oneclick".to_owned(), "[::1]:8080".to_owned()))
    );

    let disallowed = list::parse_headers_with_loopback(ipv6_headers, false);
    assert_eq!(disallowed.urls, vec!["mailto:leave@example.com"]);
    assert!(!disallowed.one_click);
    assert_eq!(list::parse_headers(ipv6_headers), disallowed);

    let ipv6_only = b"List-Unsubscribe: <HTTP://[::1]:8080/unsub>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n";
    let ipv6_only_ok = list::parse_headers_with_loopback(ipv6_only, true);
    assert_eq!(ipv6_only_ok.urls, vec!["http://[::1]:8080/unsub"]);
    assert!(ipv6_only_ok.one_click);
    assert!(list::parse_headers_with_loopback(ipv6_only, false)
        .urls
        .is_empty());

    let ipv4_only = b"List-Unsubscribe: <http://127.0.0.1:8080/unsub>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n";
    let ipv4_only_ok = list::parse_headers_with_loopback(ipv4_only, true);
    assert_eq!(ipv4_only_ok.urls, vec!["http://127.0.0.1:8080/unsub"]);
    assert!(ipv4_only_ok.one_click);

    let mixed_http = b"List-Unsubscribe: <http://[::1]:8080/unsub>, <http://example.com/unsub>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n";
    let mixed = list::parse_headers_with_loopback(mixed_http, true);
    assert!(!mixed.one_click);
    assert_eq!(
        list::project_action(&mixed.urls, mixed.one_click, true),
        Some(("web".to_owned(), "[::1]:8080".to_owned()))
    );

    for rejected_loopback_header in [
        b"List-Unsubscribe: <http://192.168.1.10:8080/unsub>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n".as_slice(),
        b"List-Unsubscribe: <http://example.com/unsub>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n".as_slice(),
        b"List-Unsubscribe: <http://[::1]/unsub>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n".as_slice(),
        b"List-Unsubscribe: <https://[::1]:8080/unsub>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n".as_slice(),
    ] {
        let m = list::parse_headers_with_loopback(rejected_loopback_header, true);
        assert!(!m.one_click);
        assert_eq!(list::project_action(&m.urls, m.one_click, true), None);
    }
}
