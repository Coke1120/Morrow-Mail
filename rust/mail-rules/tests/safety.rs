#![forbid(unsafe_code)]

use morrow_mail_rules::queue::{Enqueue, Failure, Queue, Receipt, Snapshot, Status};
use morrow_mail_rules::vacation::{next_observation, Scope, VACATION_WINDOW_MS};
use serde_json::json;

const MESSAGE_ID: &str = "<stable@fixture.invalid>";
const OTHER_ID: &str = "<other@fixture.invalid>";

fn pending(id: &str, at: i64) -> Snapshot {
    Snapshot {
        id: id.into(),
        account_id: "test".into(),
        payload_json: r#"{"to":"to@fixture.invalid","body":"Keep me","fromDisplayName":""}"#.into(),
        send_at: at,
        created_at: 0,
        status: Status::Pending,
        message_id: None,
        receipt_json: None,
        error: String::new(),
    }
}

fn restart(queue: &Queue) -> Queue {
    serde_json::from_slice(&serde_json::to_vec(queue).unwrap()).unwrap()
}

fn receipt() -> Receipt {
    Receipt {
        message_id: MESSAGE_ID.into(),
        accepted: vec!["to@fixture.invalid".into()],
        rejected: vec![],
        rejection_details: vec![],
    }
}

#[test]
fn claim_checks_current_due_time_and_retry_changes_attempt_only() {
    let mut queue = Queue::default();
    queue.insert(pending("mail", 10)).unwrap();
    assert_eq!(queue.due(10)[0].id, "mail");
    assert!(queue.set_send_at("mail", 20));
    assert!(queue.claim("mail", 10, MESSAGE_ID).unwrap().is_none());

    let first = queue
        .claim("mail", 20, MESSAGE_ID)
        .unwrap()
        .unwrap()
        .attempt;
    assert!(queue.claim("mail", 20, OTHER_ID).unwrap().is_none());
    assert_eq!(queue.cancel("mail").unwrap_err().code, "sending");
    queue
        .fail("mail", first, Failure::KnownUnsent, "", None)
        .unwrap();
    assert!(queue.due(100).is_empty());
    assert!(queue.set_send_at("mail", 30));
    let mut queue = restart(&queue);
    let claim = queue.claim("mail", 30, OTHER_ID).unwrap().unwrap();
    assert_eq!(claim.snapshot.message_id.as_deref(), Some(MESSAGE_ID));
    let second = claim.attempt;
    assert_ne!(second, first);
    assert_eq!(
        queue
            .accept("mail", first, MESSAGE_ID, Some(&receipt()))
            .unwrap_err()
            .code,
        "conflict"
    );
    assert!(queue
        .fail("mail", first, Failure::KnownUnsent, "", None)
        .is_err());
    assert!(queue.accept("mail", second, OTHER_ID, None).is_err());
    assert!(queue
        .accept("mail", second, MESSAGE_ID, Some(&receipt()))
        .unwrap());

    let mut queue = restart(&queue);
    let snapshot = queue.get("mail").unwrap().clone();
    assert!(queue
        .accept("mail", second, MESSAGE_ID, Some(&receipt()))
        .unwrap());
    let mut changed = receipt();
    changed.rejected.push("other@fixture.invalid".into());
    assert!(queue
        .accept("mail", second, MESSAGE_ID, Some(&changed))
        .is_err());
    assert!(queue
        .fail("mail", second, Failure::KnownUnsent, "", None)
        .is_err());
    assert_eq!(queue.get("mail"), Some(&snapshot));
    assert_eq!(queue.cancel("mail").unwrap().snapshot, snapshot);

    queue.insert(pending("mail", 10)).unwrap();
    let latest = queue
        .claim("mail", 10, MESSAGE_ID)
        .unwrap()
        .unwrap()
        .attempt;
    assert_ne!(latest, second);
    assert!(queue
        .accept("mail", second, MESSAGE_ID, Some(&receipt()))
        .is_err());
}

#[test]
fn recovery_requires_review_for_interrupted_partial_and_contradictory_results() {
    let mut queue = Queue::default();
    for id in ["interrupted", "partial", "contradicted"] {
        queue.insert(pending(id, 1)).unwrap();
    }
    let interrupted = queue
        .claim("interrupted", 1, MESSAGE_ID)
        .unwrap()
        .unwrap()
        .attempt;
    let partial = queue
        .claim("partial", 1, MESSAGE_ID)
        .unwrap()
        .unwrap()
        .attempt;
    let contradicted = queue
        .claim("contradicted", 1, MESSAGE_ID)
        .unwrap()
        .unwrap()
        .attempt;
    let mut partial_receipt = receipt();
    partial_receipt
        .rejected
        .push("other@fixture.invalid".into());
    queue
        .fail(
            "partial",
            partial,
            Failure::Uncertain,
            "",
            Some(&partial_receipt),
        )
        .unwrap();
    queue
        .fail(
            "contradicted",
            contradicted,
            Failure::KnownUnsent,
            "",
            Some(&receipt()),
        )
        .unwrap();

    let mut queue = restart(&queue);
    queue.recover();
    assert!(queue
        .accept("interrupted", interrupted, MESSAGE_ID, None)
        .is_err());
    assert!(queue
        .accept("partial", partial, MESSAGE_ID, Some(&partial_receipt))
        .is_err());
    assert!(queue.due(i64::MAX).is_empty());
    for (id, expected) in [
        ("interrupted", Status::Unknown),
        ("partial", Status::Partial),
        ("contradicted", Status::Unknown),
    ] {
        assert!(!queue.set_send_at(id, 0));
        assert!(queue.claim(id, i64::MAX, OTHER_ID).unwrap().is_none());
        let before = queue.get(id).unwrap().clone();
        assert_eq!(before.status, expected);
        assert_eq!(queue.cancel(id).unwrap().snapshot, before);
    }
}

fn write(caller: &str, id: &str, at: i64, body: &str) -> Enqueue {
    Enqueue {
        caller: caller.into(),
        id: id.into(),
        account_id: "test".into(),
        send_at: at,
        created_at: 0,
        idempotency_key: "send.key1".into(),
        payload_json: json!({
            "to": "to@fixture.invalid", "body": body, "subject": "🦀",
            "attachments": [{ "name": "file.txt", "storageUrl": "local:fixture" }]
        })
        .to_string(),
    }
}

#[test]
fn scoped_enqueue_survives_cancellation_and_round_trip() {
    let mut queue = Queue::default();
    let first = queue.enqueue(write("alice", "id1", 10, "body")).unwrap();
    assert!(!first.replay);
    assert!(
        !queue
            .enqueue(write("bob", "id2", 10, "body"))
            .unwrap()
            .replay
    );
    let snapshot = queue.cancel("id1").unwrap().snapshot;
    assert_eq!(snapshot.id, "id1");
    assert_eq!(
        snapshot.payload_json,
        write("alice", "id1", 10, "body").payload_json
    );

    let mut queue = restart(&queue);
    let replay = queue.enqueue(write("alice", "unused", 10, "body")).unwrap();
    assert!(replay.replay);
    assert_eq!(replay.id, first.id);
    let mut reordered = write("alice", "unused", 10, "body");
    reordered.payload_json = r#"{"subject":"🦀","to":"to@fixture.invalid","body":"body","attachments":[{"storageUrl":"local:fixture","name":"file.txt"}]}"#.into();
    assert!(queue.enqueue(reordered).unwrap().replay);
    let before = serde_json::to_vec(&queue).unwrap();
    assert_eq!(
        queue
            .enqueue(write("alice", "unused", 11, "body"))
            .unwrap_err()
            .code,
        "INVALID_REQUEST"
    );
    assert!(queue
        .enqueue(write("alice", "unused", 10, "changed"))
        .is_err());
    let mut changed_attachment = write("alice", "unused", 10, "body");
    changed_attachment.payload_json = changed_attachment
        .payload_json
        .replace("file.txt", "different.txt");
    assert!(queue.enqueue(changed_attachment).is_err());
    let mut changed_account = write("alice", "unused", 10, "body");
    changed_account.account_id = "different".into();
    assert!(queue.enqueue(changed_account).is_err());
    assert!(queue.insert(pending("id1", 10)).is_err());
    assert_eq!(serde_json::to_vec(&queue).unwrap(), before);
}

#[test]
fn vacation_window_is_scoped_and_clock_rollback_suppresses_observation() {
    let scope = Scope {
        account_id: "mail".into(),
        setting_id: "vacation".into(),
        sender_id: "sender".into(),
    };
    let at = VACATION_WINDOW_MS;
    let prior = next_observation(scope.clone(), None, at).unwrap().unwrap();
    for now in [i64::MIN, at - 1, at, at + VACATION_WINDOW_MS - 1] {
        assert_eq!(
            next_observation(scope.clone(), Some(&prior), now).unwrap(),
            None
        );
    }
    assert_eq!(
        next_observation(scope.clone(), Some(&prior), at + VACATION_WINDOW_MS)
            .unwrap()
            .unwrap()
            .at,
        at * 2
    );
    assert!(next_observation(scope.clone(), Some(&prior), i64::MAX)
        .unwrap()
        .is_some());

    let other = Scope {
        sender_id: "other".into(),
        ..scope
    };
    assert!(next_observation(other.clone(), Some(&prior), at).is_err());
    assert!(next_observation(other, None, at).unwrap().is_some());
}
