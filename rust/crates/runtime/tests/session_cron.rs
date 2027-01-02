//! Exercise registered messages across real session writer leases, store
//! reopens, wire requests and the native scheduler.

use runtime::{
    cron_schedule,
    session_cron::{BindingId as Uuid, Operation},
    Session,
};
use serde_json::json;

fn operation(value: serde_json::Value) -> Operation {
    serde_json::from_value(value).unwrap()
}

#[test]
fn session_cron_is_bound_and_claims_survive_restart() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("owner.jsonl");
    let binding = Uuid::new_v4();
    let mut session = Session::new().with_persistence_path(path.clone());
    let sid = session.session_id.clone();
    let store = session.cron_store().unwrap();
    let create = json!({"op":"create","request_id":Uuid::new_v4(),"cron":{
        "kind":"at","schedule":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs().to_string(),"prompt":"wake up","delivery":"queue"}});
    let saved = store.apply(binding, operation(create.clone())).unwrap();
    let id = &saved.view.crons[0].cron_id;
    assert_eq!(
        store
            .apply(binding, operation(create))
            .unwrap()
            .view
            .crons
            .len(),
        1
    );
    assert!(store.apply(Uuid::new_v4(), Operation::List).is_err());
    assert!(store
        .apply(
            binding,
            Operation::SteerDue {
                cron_id: id.clone()
            }
        )
        .unwrap()
        .claimed
        .is_none());
    let claim = store
        .apply(binding, Operation::Tick)
        .unwrap()
        .claimed
        .unwrap();
    assert_eq!(claim.prompt, "wake up");
    drop(store);
    drop(session);

    session = Session::new().with_persistence_path(path);
    session.session_id = sid;
    let resumed = session.cron_store().unwrap();
    let again = resumed.apply(binding, Operation::Tick).unwrap();
    assert!(again.claimed.is_none());
    assert_eq!(again.view.crons[0].last_status.as_deref(), Some("unknown"));
    assert!(again.view.next_run_at.is_none());
    assert_eq!(json!(again.view)["crons"][0]["schedule_state"], "finished");
    let enable = json!({"op":"update","cron_id":id,"changes":{"enabled":true}});
    assert!(resumed.apply(binding, operation(enable.clone())).is_err());
    let trigger = json!({"op":"trigger","cron_id":id,"request_id":Uuid::new_v4()});
    let manual = resumed
        .apply(binding, operation(trigger.clone()))
        .unwrap()
        .claimed
        .unwrap();
    assert!(resumed
        .apply(binding, operation(trigger))
        .unwrap()
        .claimed
        .is_none());
    resumed.finish(binding, &manual, "ok").unwrap();
    let after = resumed.finish(binding, &claim, "error").unwrap();
    assert_eq!(after.crons[0].last_status.as_deref(), Some("ok"));
    assert_eq!(after.crons[0].run_count, 2);
    assert_eq!(json!(after)["crons"][0]["schedule_state"], "finished");
    let edit_zone = json!({"op":"update","cron_id":id,"changes":{"tz":"Asia/Tokyo"}});
    let edited = resumed.apply(binding, operation(edit_zone)).unwrap();
    assert_eq!(json!(edited.view)["crons"][0]["schedule_state"], "finished");
    assert!(resumed.apply(binding, operation(enable.clone())).is_err());
    let same_time = format!("0{}", after.crons[0].schedule);
    let retry = json!({"op":"update","cron_id":id,"changes":{"schedule":same_time,"enabled":true}});
    assert!(resumed.apply(binding, operation(retry)).is_err());
    let reschedule = json!({"op":"update","cron_id":id,"changes":{"schedule":"4102444800"}});
    let changed = resumed.apply(binding, operation(reschedule)).unwrap();
    assert_eq!(json!(changed.view)["crons"][0]["schedule_state"], "paused");
    let enabled = resumed.apply(binding, operation(enable)).unwrap();
    assert_eq!(json!(enabled.view)["crons"][0]["schedule_state"], "active");
    assert_eq!(enabled.view.crons[0].last_status.as_deref(), Some("ok"));
}

#[test]
fn session_cron_rejects_target_override_and_pauses_on_handover() {
    let temp = tempfile::tempdir().unwrap();
    let session = Session::new().with_persistence_path(temp.path().join("owner.jsonl"));
    let store = session.cron_store().unwrap();
    let binding = Uuid::new_v4();
    let mut create = json!({"op":"create","request_id":Uuid::new_v4(),"cron":{
        "schedule":"@every 1h30m","prompt":"update","cwd":"/tmp","delivery":"steer"}});
    assert!(store.apply(binding, operation(create.clone())).is_err());
    create["cron"].as_object_mut().unwrap().remove("cwd");
    let saved = store.apply(binding, operation(create)).unwrap();
    assert_eq!(saved.view.crons[0].schedule, "5400");
    assert!(saved.view.crons[0].delivery.is_steer());
    assert!(saved.view.next_run_at.is_some());
    let adopted = store.apply(binding, Operation::PauseAll).unwrap();
    assert!(adopted.view.next_run_at.is_none());
    assert!(!adopted.view.crons[0].enabled);
}

#[test]
fn session_cron_weekday_delivery_survives_resume() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("weekdays.jsonl");
    let binding = Uuid::new_v4();
    let first = Session::new().with_persistence_path(path.clone());
    let cases = [
        ("1-5", 1_798_416_000),
        ("MON-FRI", 1_798_416_000),
        ("Monday-Friday", 1_798_416_000),
        ("0", 1_798_329_600),
        ("7", 1_798_329_600),
        ("SUN", 1_798_329_600),
        ("5-7", 1_798_329_600),
        ("0-6/2", 1_798_329_600),
        ("2,7", 1_798_329_600),
    ];
    let store = first.cron_store().unwrap();
    let create = |day: &str| {
        operation(json!({"op":"create","request_id":Uuid::new_v4(),"cron":{
         "schedule":format!("0 9 * * {day}"),"tz":"Asia/Tokyo","prompt":day}}))
    };
    assert!(store.apply(binding, create("8")).is_err());
    for (day, _) in cases {
        store.apply(binding, create(day)).unwrap();
    }
    let sid = first.session_id.clone();
    drop(store);
    drop(first);
    let mut second = Session::new().with_persistence_path(path);
    second.session_id = sid;
    let jobs = second
        .cron_store()
        .unwrap()
        .apply(binding, Operation::List)
        .unwrap()
        .view
        .crons;
    assert_eq!(jobs.len(), cases.len());
    // Saturday 2026-12-26 12:00 JST. Next occurrence should be Sunday or Monday at 09:00 JST.
    for (day, scheduled) in cases {
        let job = jobs.iter().find(|job| job.prompt == day).unwrap();
        assert_eq!(
            cron_schedule::next_run_after(job, 1_798_254_000),
            Some(scheduled),
            "{day}"
        );
    }
}

#[path = "common/live_nexus.rs"]
mod live_nexus;

fn live_store(path: &str) -> runtime::session_cron::SessionCron {
    let fs = std::sync::Arc::new(live_nexus::backend());
    let session = Session::load_from_path_with(fs.as_ref(), std::path::Path::new(path))
        .unwrap()
        .with_fs_backend(fs);
    session.cron_store().unwrap()
}

#[test]
#[ignore = "real mTLS daemon; e2e/nexus-a2a/run.sh owns the fixture"]
fn live_registered_cron_claim() {
    use runtime::FsBackend;
    let fs = std::sync::Arc::new(live_nexus::backend());
    let root = format!("/agents/live-probe/cron-{}", Uuid::new_v4());
    fs.create_dir_all(&root).unwrap();
    let path = format!("{root}/session.jsonl");
    let session = Session::new()
        .with_persistence_path(&path)
        .with_fs_backend(fs);
    session.initialize_persistence().unwrap();
    let binding = Uuid::new_v4();
    let store = session.cron_store().unwrap();
    let id = store.provision(binding).unwrap().unwrap();
    let store = store.with_journal(Some(id));
    let job = operation(json!({"op":"create","request_id":Uuid::new_v4(),"cron":{
        "kind":"at","schedule":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs().to_string(),
        "prompt":"managed cron claim","delivery":"queue"}}));
    store.apply(binding, job).unwrap();
    assert!(store.apply(Uuid::new_v4(), Operation::List).is_err());
    assert!(live_store(&path)
        .with_journal(Some(Uuid::new_v4()))
        .apply(binding, Operation::Tick)
        .is_err());

    let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
    let stores = [live_store(&path), live_store(&path)];
    let workers = stores.map(|worker| {
        let barrier = gate.clone();
        std::thread::spawn(move || {
            barrier.wait();
            worker
                .with_journal(Some(id))
                .apply(binding, Operation::Tick)
                .ok()
                .and_then(|out| out.claimed)
        })
    });
    let claims: Vec<_> = workers
        .into_iter()
        .filter_map(|w| w.join().unwrap())
        .collect();
    assert_eq!(claims.len(), 1);
    let view = store.finish(binding, &claims[0], "ok").unwrap();
    assert_eq!(view.crons[0].run_count, 1);
    let receipt = std::env::var("NEXUS_CRON_RECEIPT").unwrap();
    std::fs::write(
        receipt,
        json!({"path":path,"binding":binding,"journal":id}).to_string(),
    )
    .unwrap();
}

#[test]
#[ignore = "real mTLS daemon restart; e2e/nexus-a2a/run.sh owns stop/start"]
fn live_registered_cron_recovery() {
    let receipt = std::env::var("NEXUS_CRON_RECEIPT").unwrap();
    let before: serde_json::Value =
        serde_json::from_slice(&std::fs::read(receipt).unwrap()).unwrap();
    let id = serde_json::from_value(before["journal"].clone()).unwrap();
    let binding = serde_json::from_value(before["binding"].clone()).unwrap();
    let store = live_store(before["path"].as_str().unwrap()).with_journal(Some(id));
    let result = store.apply(binding, Operation::Tick).unwrap();
    assert!(result.claimed.is_none());
    assert_eq!(result.view.crons.len(), 1);
    let job = &result.view.crons[0];
    assert_eq!(job.run_count, 1);
    assert_eq!(job.last_status.as_deref(), Some("ok"));
    assert_eq!(job.prompt, "managed cron claim");
}
