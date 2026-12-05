#![forbid(unsafe_code)]

use morrow_ai_assistant::{
    next_brain_due, Assistant, Cadence, Connection, Error, JobKind, Selection,
};
use std::fs;
use uuid::Uuid;

fn connection() -> Connection {
    Connection {
        target: Uuid::new_v4(),
        revision: 1,
        ready: true,
        provider_allows_background: true,
    }
}

#[test]
fn failed_revocation_closes_admission_and_room_stays_locked() {
    let dir = tempfile::tempdir().unwrap();
    let connection = connection();
    let mut ai = Assistant::open(dir.path(), connection).unwrap();
    assert!(Assistant::open(dir.path(), connection).is_err());
    ai.grant_background(ai.status().token).unwrap();
    let job = ai.start_due(1, JobKind::Brain, 0).unwrap().unwrap();

    let path = dir.path().join("assistant-settings.json");
    fs::rename(&path, dir.path().join("saved-settings")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(matches!(ai.finish(1, job, 42, true), Err(Error::Io(_))));
    assert!(ai.revoke_background().is_err());
    assert!(!ai.status().background);
    assert!(matches!(ai.check(1, job), Err(Error::Consent)));
    assert!(matches!(ai.finish(1, job, 42, true), Err(Error::Consent)));
    assert_eq!(ai.pending(), 0);

    fs::remove_dir(path).unwrap();
    ai.revoke_background().unwrap();
    drop(ai);
    assert!(
        !Assistant::open(dir.path(), connection)
            .unwrap()
            .status()
            .background
    );
}

#[test]
fn brain_never_dispatches_after_persist_failure() {
    let dir = tempfile::tempdir().unwrap();
    let mut ai = Assistant::open(dir.path(), connection()).unwrap();
    ai.grant_background(ai.status().token).unwrap();
    let path = dir.path().join("assistant-settings.json");
    fs::rename(&path, dir.path().join("saved-settings")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(ai.start_due(1, JobKind::Brain, 100).is_err());
    assert_eq!(ai.pending(), 0);
    assert_eq!(ai.brain_due(), Some(0));
}

#[test]
fn timeline_requires_owner_source_consent_and_one_use_review() {
    let dir = tempfile::tempdir().unwrap();
    let mut ai = Assistant::open(dir.path(), connection()).unwrap();
    let revision = Uuid::new_v4();
    let selection = Selection {
        revision,
        messages: [(Uuid::new_v4(), Uuid::new_v4())].into(),
        omitted: 1,
        case: false,
    };
    let capture = ai.prepare_timeline(1, selection, 0).unwrap();

    assert!(matches!(
        ai.start_timeline(2, capture, revision, true, true, 0),
        Err(Error::Manifest)
    ));
    assert!(matches!(
        ai.start_timeline(1, capture, revision, true, false, 0),
        Err(Error::Partial)
    ));
    assert!(matches!(
        ai.start_timeline(1, capture, Uuid::new_v4(), true, true, 0),
        Err(Error::SourceChanged)
    ));
    let job = ai
        .start_timeline(1, capture, revision, true, true, 0)
        .unwrap();
    assert!(matches!(
        ai.start_timeline(1, capture, revision, true, true, 0),
        Err(Error::Manifest)
    ));
    assert!(matches!(ai.cancel(2, job), Err(Error::NotFound)));
    ai.close_owner(1);
    assert!(matches!(
        ai.check_timeline_source(1, capture, revision, 0),
        Err(Error::Manifest)
    ));
    assert!(matches!(ai.check(1, job), Err(Error::Consent)));
    assert_eq!(ai.suspend(), 1);
    ai.finish(1, job, 0, false).unwrap();
    assert_eq!(ai.pending(), 0);
}

#[test]
fn completed_timeline_source_proof_is_owner_bound_and_expires() {
    let dir = tempfile::tempdir().unwrap();
    let mut ai = Assistant::open(dir.path(), connection()).unwrap();
    let revision = Uuid::new_v4();
    let capture = ai
        .prepare_timeline(
            1,
            Selection {
                revision,
                messages: [(Uuid::new_v4(), Uuid::new_v4())].into(),
                omitted: 0,
                case: false,
            },
            0,
        )
        .unwrap();
    let job = ai
        .start_timeline(1, capture, revision, true, true, 0)
        .unwrap();
    ai.finish(1, job, 350_000, true).unwrap();
    assert_eq!(ai.pending(), 0);
    ai.check_timeline_source(1, capture, revision, 650_000)
        .unwrap();
    assert!(matches!(
        ai.check_timeline_source(2, capture, revision, 350_000),
        Err(Error::Manifest)
    ));
    assert!(matches!(
        ai.check_timeline_source(1, capture, revision, 650_001),
        Err(Error::Manifest)
    ));
}

#[test]
fn brain_success_write_can_retry_with_original_time_or_be_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let connection = connection();
    let mut ai = Assistant::open(dir.path(), connection).unwrap();
    let start = |ai: &mut Assistant| {
        ai.start_manual(1, JobKind::Brain, ai.status().token)
            .unwrap()
    };
    let path = dir.path().join("assistant-settings.json");
    let job = start(&mut ai);
    fs::create_dir(&path).unwrap();
    assert!(matches!(ai.finish(1, job, 42, true), Err(Error::Io(_))));
    assert_eq!(ai.pending(), 1);
    assert_eq!(ai.brain_due(), Some(0));

    fs::remove_dir(&path).unwrap();
    ai.finish(1, job, 100, true).unwrap();
    assert_eq!(ai.pending(), 0);
    let due = next_brain_due(Cadence::Daily, Some(42), None);
    assert_eq!(ai.brain_due(), due);
    drop(ai);
    let mut ai = Assistant::open(dir.path(), connection).unwrap();
    assert_eq!(ai.brain_due(), due);

    let job = start(&mut ai);
    fs::rename(&path, dir.path().join("saved-settings")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(matches!(ai.finish(1, job, 200, true), Err(Error::Io(_))));
    ai.cancel(1, job).unwrap();
    fs::remove_dir(&path).unwrap();
    fs::rename(dir.path().join("saved-settings"), &path).unwrap();
    assert!(matches!(ai.finish(1, job, 300, true), Err(Error::Consent)));
    assert_eq!(ai.pending(), 0);
    assert_eq!(ai.brain_due(), due);
}
