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

#[test]
fn list_folded_unsubscribe_post_unfolds_without_spurious_whitespace() {
    for folded in [
        b"From: list@example.com\r\nList-Unsubscribe: <https://example.com/unsub>\r\nList-Unsubscribe-Post:\r\n List-Unsubscribe=One-Click\r\nDKIM-Signature: v=1; d=example.com; s=sel1; h=from; bh=x; b=y\r\n\r\n".as_slice(),
        b"From: list@example.com\r\nList-Unsubscribe: <https://example.com/unsub>\r\nList-Unsubscribe-Post:\r\n\tList-Unsubscribe=One-Click\r\nDKIM-Signature: v=1; d=example.com; s=sel1; h=from; bh=x; b=y\r\n\r\n".as_slice(),
        b"From: list@example.com\r\nList-Unsubscribe: <https://example.com/unsub>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n \r\nDKIM-Signature: v=1; d=example.com; s=sel1; h=from; bh=x; b=y\r\n\r\n".as_slice(),
        b"From: list@example.com\r\nList-Unsubscribe: <https://example.com/unsub>\r\nList-Unsubscribe-Post:   \r\n  \r\n\tList-Unsubscribe=One-Click  \r\n\t \r\nDKIM-Signature: v=1; d=example.com; s=sel1; h=from; bh=x; b=y\r\n\r\n".as_slice(),
    ] {
        let meta = list::parse_headers(folded);
        assert!(meta.one_click, "expected one_click for folded header");
        assert_eq!(
            list::dkim_candidate(folded).as_deref(),
            Some("https://example.com/unsub"),
            "expected dkim_candidate for folded header"
        );
    }

    // Folding inside the token inserts a space per RFC 5322 and must not match One-Click.
    let split_token = b"From: list@example.com\r\nList-Unsubscribe: <https://example.com/unsub>\r\nList-Unsubscribe-Post: List-Unsubscribe=\r\n One-Click\r\nDKIM-Signature: v=1; d=example.com; s=sel1; h=from; bh=x; b=y\r\n\r\n";
    assert!(!list::parse_headers(split_token).one_click);
    assert_eq!(list::dkim_candidate(split_token), None);
}

#[test]
fn dsn_supports_rfc2046_and_rfc3464_boundary_edge_cases() {
    // 1. Mixed \r\n\n and \n\r\n header/body separators.
    let mixed_crlf_lf = b"To: Sender <author@example.com>\r\nContent-Type: multipart/report; report-type=delivery-status; boundary=\"b=1\"\r\n\n--b=1\r\nContent-Type: text/plain\n\r\nDelivery report\r\n--b=1\r\nContent-Type: message/delivery-status\r\n\nReporting-MTA: dns; mx.example.com\r\n\r\nFinal-Recipient: rfc822; gone@example.com\r\nAction: failed\r\nStatus: 5.1.1\r\n--b=1\r\nContent-Type: text/rfc822-headers\n\r\nMessage-ID: <orig@example.com>\r\n--b=1--\r\n";
    assert_eq!(
        dsn::from_report(mixed_crlf_lf, true),
        dsn::Report::Failed {
            kind: "report",
            id: "<orig@example.com>".to_owned(),
            failed: "gone@example.com".to_owned(),
            notified: "author@example.com".to_owned(),
        }
    );

    // 2. Trailing semicolon on Content-Type.
    let trailing_semi = b"To: author@example.com\r\nContent-Type: multipart/report; report-type=delivery-status; boundary=\"b=1\"; \r\n\r\n--b=1\r\nContent-Type: text/plain\r\n\r\nDelivery report\r\n--b=1\r\nContent-Type: message/delivery-status\r\n\r\nReporting-MTA: dns; mx.example.com\r\n\r\nFinal-Recipient: rfc822; gone@example.com\r\nAction: delayed\r\nStatus: 4.4.1\r\n--b=1--\r\n";
    assert_eq!(
        dsn::from_report(trailing_semi, true),
        dsn::Report::Delayed {
            kind: "report",
            delayed: true,
            notified: "author@example.com".to_owned(),
        }
    );

    // Mid-header double semicolon remains rejected.
    let double_semi = b"To: author@example.com\r\nContent-Type: multipart/report;; report-type=delivery-status; boundary=\"b=1\"\r\n\r\n--b=1\r\nContent-Type: text/plain\r\n\r\nDelivery report\r\n--b=1\r\nContent-Type: message/delivery-status\r\n\r\nReporting-MTA: dns; mx.example.com\r\n\r\nFinal-Recipient: rfc822; gone@example.com\r\nAction: delayed\r\nStatus: 4.4.1\r\n--b=1--\r\n";
    assert_eq!(
        dsn::from_report(double_semi, true),
        dsn::Report::Unclassified { kind: "report" }
    );

    // 3. Adjacent boundaries must not skip closing or start boundary.
    let adjacent_closing = b"To: author@example.com\r\nContent-Type: multipart/report; report-type=delivery-status; boundary=\"b=1\"\r\n\r\n--b=1\r\nContent-Type: text/plain\r\n\r\nDelivery report\r\n--b=1\r\nContent-Type: message/delivery-status\r\n\r\nReporting-MTA: dns; mx.example.com\r\n\r\nFinal-Recipient: rfc822; gone@example.com\r\nAction: delayed\r\nStatus: 4.4.1\r\n--b=1\r\n--b=1--\r\n";
    assert_eq!(
        dsn::from_report(adjacent_closing, true),
        dsn::Report::Delayed {
            kind: "report",
            delayed: true,
            notified: "author@example.com".to_owned(),
        }
    );
    let adjacent_start = b"To: author@example.com\r\nContent-Type: multipart/report; report-type=delivery-status; boundary=\"b=1\"\r\n\r\n--b=1\r\n--b=1\r\nContent-Type: text/plain\r\n\r\nDelivery report\r\n--b=1\r\nContent-Type: message/delivery-status\r\n\r\nReporting-MTA: dns; mx.example.com\r\n\r\nFinal-Recipient: rfc822; gone@example.com\r\nAction: delayed\r\nStatus: 4.4.1\r\n--b=1--\r\n";
    assert_eq!(
        dsn::from_report(adjacent_start, true),
        dsn::Report::Delayed {
            kind: "report",
            delayed: true,
            notified: "author@example.com".to_owned(),
        }
    );

    // 4. Headerless explanation part defaults to text/plain (CRLF, LF, and empty body).
    for headerless in [
        b"To: author@example.com\r\nContent-Type: multipart/report; report-type=delivery-status; boundary=\"b=1\"\r\n\r\n--b=1\r\n\r\nYour message bounced.\r\n--b=1\r\nContent-Type: message/delivery-status\r\n\r\nReporting-MTA: dns; mx.example.com\r\n\r\nFinal-Recipient: rfc822; gone@example.com\r\nAction: delayed\r\nStatus: 4.4.1\r\n--b=1--\r\n".as_slice(),
        b"To: author@example.com\nContent-Type: multipart/report; report-type=delivery-status; boundary=\"b=1\"\n\n--b=1\n\nYour message bounced.\n--b=1\nContent-Type: message/delivery-status\n\nReporting-MTA: dns; mx.example.com\n\nFinal-Recipient: rfc822; gone@example.com\nAction: delayed\nStatus: 4.4.1\n--b=1--\n".as_slice(),
        b"To: author@example.com\r\nContent-Type: multipart/report; report-type=delivery-status; boundary=\"b=1\"\r\n\r\n--b=1\r\n\r\n--b=1\r\nContent-Type: message/delivery-status\r\n\r\nReporting-MTA: dns; mx.example.com\r\n\r\nFinal-Recipient: rfc822; gone@example.com\r\nAction: delayed\r\nStatus: 4.4.1\r\n--b=1--\r\n".as_slice(),
    ] {
        assert_eq!(
            dsn::from_report(headerless, true),
            dsn::Report::Delayed {
                kind: "report",
                delayed: true,
                notified: "author@example.com".to_owned(),
            }
        );
    }

    // 5. Multiple blank lines between DSN blocks.
    let multi_blank = b"To: author@example.com\r\nContent-Type: multipart/report; report-type=delivery-status; boundary=\"b=1\"\r\n\r\n--b=1\r\nContent-Type: text/plain\r\n\r\nDelivery report\r\n--b=1\r\nContent-Type: message/delivery-status\r\n\r\nReporting-MTA: dns; mx.example.com\r\n\r\n\r\nFinal-Recipient: rfc822; gone@example.com\r\nAction: failed\r\nStatus: 5.1.1\r\n\r\n--b=1\r\nContent-Type: text/rfc822-headers\r\n\r\nMessage-ID: <orig@example.com>\r\n--b=1--\r\n";
    assert_eq!(
        dsn::from_report(multi_blank, true),
        dsn::Report::Failed {
            kind: "report",
            id: "<orig@example.com>".to_owned(),
            failed: "gone@example.com".to_owned(),
            notified: "author@example.com".to_owned(),
        }
    );
}

#[test]
fn sieve_enforces_literal_crlf_supports_literal_scripts_and_validates_vacation_dates() {
    // 1. Non-terminal literal must be followed by \r\n (or valid same-line continuation), not smashed into next token.
    for malformed in [
        "{3+}\r\n外OK\r\n".as_bytes(),
        "{3+}\r\n外\nOK\r\n".as_bytes(),
        "{3+}\r\n外XYZ\r\nOK\r\n".as_bytes(),
        "{3+}\r\n外\rOK\r\n".as_bytes(),
        b"\"SIEVE\" {8+}\r\nvacation EXTRA\r\nOK\r\n".as_slice(),
        b"{4+}\r\nmain active\r\nOK\r\n".as_slice(),
    ] {
        assert_eq!(
            sieve::parse_response(malformed),
            Err(sieve::ResponseError::InvalidResponse),
            "expected InvalidResponse for {malformed:?}"
        );
    }
    for incomplete in ["{3+}\r\n外".as_bytes(), "{3+}\r\n外\r".as_bytes()] {
        assert_eq!(
            sieve::parse_response(incomplete),
            Err(sieve::ResponseError::Incomplete)
        );
    }

    // 2. parse_scripts supports literal script names (inactive, ACTIVE, UTF-8, named "OK", mixed with quoted).
    let wire = "{4+}\r\nmain\r\n{3+}\r\n外 ACTIVE\r\n{2+}\r\nOK\r\n\"other\\\"script\"\r\nOK (WARNINGS) {2+}\r\nhi\r\n".as_bytes();
    let resp = sieve::parse_response(wire).unwrap();
    assert_eq!(
        sieve::parse_scripts(&resp.lines),
        Some(vec![
            sieve::Script {
                name: "main".to_owned(),
                active: false,
            },
            sieve::Script {
                name: "外".to_owned(),
                active: true,
            },
            sieve::Script {
                name: "OK".to_owned(),
                active: false,
            },
            sieve::Script {
                name: "other\"script".to_owned(),
                active: false,
            },
        ])
    );
    // Reject malformed literal script rows.
    assert_eq!(
        sieve::parse_scripts(&["{4+}".into(), "main".into(), " active".into(), "OK".into()]),
        None
    );
    assert_eq!(
        sieve::parse_scripts(&["{4+}".into(), "main".into(), "OK".into()]),
        None
    );
    assert_eq!(
        sieve::parse_scripts(&["{4+}".into(), "ab".into(), "".into(), "OK".into()]),
        None
    );

    // 3. parse_vacation: DATES scan must not bleed into text: body, must reject invalid dates & duplicate ge/lt.
    let plain_with_date_in_text = "require [\"vacation\"];\nvacation :days 1 text:\ncurrentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-01-01\"\n.\n;\n";
    assert_eq!(
        sieve::parse_vacation(plain_with_date_in_text),
        Some(sieve::Vacation {
            mode: "always",
            subject: String::new(),
            message: "currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-01-01\"".to_owned(),
            start: String::new(),
            end: String::new(),
        })
    );

    let scheduled_with_date_in_text = "require [\"vacation\", \"date\", \"relational\"];\nif currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-03-01\" {\n  vacation :days 1 text:\ncurrentdate :value \"lt\" :zone \"+0000\" \"date\" \"2026-05-01\"\n.\n;\n}\n";
    assert_eq!(
        sieve::parse_vacation(scheduled_with_date_in_text),
        Some(sieve::Vacation {
            mode: "scheduled",
            subject: String::new(),
            message: "currentdate :value \"lt\" :zone \"+0000\" \"date\" \"2026-05-01\"".to_owned(),
            start: "2026-03-01T00:00:00.000Z".to_owned(),
            end: String::new(),
        })
    );

    // Leap year valid date accepted.
    let leap_ok = "require [\"vacation\", \"date\", \"relational\"];\nif currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2024-02-29\" {\n  vacation :days 1 \"Away\";\n}\n";
    assert_eq!(
        sieve::parse_vacation(leap_ok).map(|v| v.start),
        Some("2024-02-29T00:00:00.000Z".to_owned())
    );

    // Invalid calendar dates rejected.
    for bad_date in [
        "2026-02-31",
        "2026-02-29",
        "1900-02-29",
        "2026-04-31",
        "2026-13-01",
        "2026-00-10",
        "2026-01-00",
    ] {
        let script = format!(
            "require [\"vacation\", \"date\", \"relational\"];\nif currentdate :value \"ge\" :zone \"+0000\" \"date\" \"{bad_date}\" {{\n  vacation :days 1 \"Away\";\n}}\n"
        );
        assert_eq!(
            sieve::parse_vacation(&script),
            None,
            "expected rejection for invalid date {bad_date}"
        );
    }

    // Duplicate ge or duplicate lt rejected.
    let dup_ge = "require [\"vacation\", \"date\", \"relational\"];\nif allof (\n  currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-01-01\",\n  currentdate :value \"ge\" :zone \"+0000\" \"date\" \"2026-01-02\"\n) {\n  vacation :days 1 \"Away\";\n}\n";
    assert_eq!(sieve::parse_vacation(dup_ge), None);

    let dup_lt = "require [\"vacation\", \"date\", \"relational\"];\nif allof (\n  currentdate :value \"lt\" :zone \"+0000\" \"date\" \"2026-01-01\",\n  currentdate :value \"lt\" :zone \"+0000\" \"date\" \"2026-01-02\"\n) {\n  vacation :days 1 \"Away\";\n}\n";
    assert_eq!(sieve::parse_vacation(dup_lt), None);
}
