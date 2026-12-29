use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::control::Integration;

static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

const ON: Environment = Environment {
    do_not_track: false,
    ci: false,
};
const DO_NOT_TRACK: Environment = Environment {
    do_not_track: true,
    ci: false,
};
const CI: Environment = Environment {
    do_not_track: false,
    ci: true,
};

fn fresh_home() -> StashHome {
    let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
    let control = Path::new("/tmp").join(format!("stash-opt-out-{}-{id}", std::process::id()));
    let home = StashHome::with_control_root(control.with_extension("data"), control).unwrap();
    let _ = std::fs::remove_dir_all(home.root());
    home
}

fn file(home: &StashHome) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(home.usage_analytics_state()).unwrap()).unwrap()
}

fn write_file(home: &StashHome, text: &str) {
    home.prepare_usage_analytics_dir().unwrap();
    std::fs::write(home.usage_analytics_state(), text).unwrap();
}

fn off(reason: Off) -> Recorded {
    Recorded::off(reason)
}

#[test]
fn a_variable_is_set_unless_it_is_missing_empty_0_or_false() {
    let set = |value: Option<&str>| is_set(value.map(OsStr::new));

    assert!(set(Some("true")));
    assert!(set(Some("1")));
    assert!(set(Some("yes")));
    assert!(!set(None));
    assert!(!set(Some("")));
    assert!(!set(Some("0")));
    assert!(!set(Some("false")));
    assert!(!set(Some("FALSE")));
}

#[test]
fn a_daemon_with_no_file_and_no_variable_is_on_and_writes_nothing() {
    let home = fresh_home();

    let usage = UsageState::load(home.clone(), ON);

    assert_eq!(usage.recorded(), Recorded::ON);
    assert!(!home.usage_analytics_state().exists());
}

#[test]
fn a_daemon_started_with_do_not_track_records_off() {
    let home = fresh_home();

    let usage = UsageState::load(home.clone(), DO_NOT_TRACK);

    assert_eq!(usage.recorded(), off(Off::DoNotTrack));
    assert_eq!(
        file(&home),
        serde_json::json!({ "v": 1, "analytics": "off", "reason": "do_not_track" })
    );
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[test]
fn a_reported_variable_turns_off_and_stays_off_until_enable() {
    let home = fresh_home();
    let mut usage = UsageState::load(home.clone(), ON);

    assert_eq!(usage.report(CI, None), Ok(off(Off::Ci)));
    assert_eq!(usage.report(ON, None), Ok(off(Off::Ci)));
    assert_eq!(usage.report(ON, Some(Analytics::On)), Ok(Recorded::ON));
    assert_eq!(file(&home)["analytics"], "on");
    assert_eq!(file(&home).get("reason"), None);
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[test]
fn enable_under_do_not_track_or_ci_leaves_it_off_and_names_the_variable() {
    let home = fresh_home();
    let mut usage = UsageState::load(home.clone(), ON);
    usage.report(ON, Some(Analytics::Off)).unwrap();

    assert_eq!(
        usage.report(DO_NOT_TRACK, Some(Analytics::On)),
        Ok(off(Off::DoNotTrack))
    );
    assert_eq!(usage.report(CI, Some(Analytics::On)), Ok(off(Off::Ci)));
    assert_eq!(file(&home)["analytics"], "off");
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[test]
fn disable_turns_off_and_keeps_the_schedule_and_enable_keeps_it_too() {
    let home = fresh_home();
    write_file(
        &home,
        r#"{"v":1,"analytics":"on","next_send_at":1234,"operations":{}}"#,
    );
    let mut usage = UsageState::load(home.clone(), ON);
    assert_eq!(usage.recorded(), Recorded::ON);

    assert_eq!(
        usage.report(ON, Some(Analytics::Off)),
        Ok(off(Off::Disabled))
    );
    assert_eq!(file(&home)["reason"], "disabled");
    assert_eq!(file(&home)["next_send_at"], 1234);
    usage.report(ON, Some(Analytics::On)).unwrap();
    assert_eq!(file(&home)["next_send_at"], 1234);
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[test]
fn the_folder_is_private_and_holds_state_json() {
    use std::os::unix::fs::PermissionsExt;
    let home = fresh_home();

    UsageState::load(home.clone(), ON)
        .report(ON, Some(Analytics::Off))
        .unwrap();

    let folder = home.root().join("usage-analytics");
    assert_eq!(home.usage_analytics_state(), folder.join("state.json"));
    let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[test]
fn a_file_that_does_not_parse_is_off_until_a_command_writes_it_again() {
    let home = fresh_home();
    write_file(&home, "{");
    let mut usage = UsageState::load(home.clone(), ON);

    assert_eq!(recorded(&home), Some((off(Off::Unreadable), None)));
    assert_eq!(usage.report(CI, None), Ok(off(Off::Unreadable)));
    assert_eq!(
        std::fs::read_to_string(home.usage_analytics_state()).unwrap(),
        "{"
    );
    assert_eq!(usage.report(ON, Some(Analytics::On)), Ok(Recorded::ON));
    assert_eq!(file(&home)["v"], 1);
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[test]
fn a_file_that_is_not_newer_reads_and_a_file_of_a_newer_stash_is_off_and_never_written() {
    let home = fresh_home();
    write_file(&home, r#"{"v":0,"analytics":"on"}"#);
    assert_eq!(recorded(&home), Some((Recorded::ON, None)));

    let newer = r#"{"v":2,"analytics":"on","start_at":1}"#;
    write_file(&home, newer);
    let mut usage = UsageState::load(home.clone(), DO_NOT_TRACK);

    assert_eq!(usage.recorded(), off(Off::Newer));
    for set in [Analytics::On, Analytics::Off] {
        let error = usage.report(ON, Some(set)).unwrap_err();
        assert!(error.contains("upgrade Stash"), "{error}");
    }
    assert_eq!(
        std::fs::read_to_string(home.usage_analytics_state()).unwrap(),
        newer
    );
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[test]
fn a_report_that_cannot_be_written_keeps_the_old_state_and_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let home = fresh_home();
    let mut usage = UsageState::load(home.clone(), ON);
    usage.report(CI, None).unwrap();
    usage.report(ON, Some(Analytics::On)).unwrap();
    let folder = home.usage_analytics_dir();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();

    let refused = usage.report(ON, Some(Analytics::Off));

    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(usage.recorded(), Recorded::ON);
    assert_eq!(file(&home)["analytics"], "on");
    std::fs::remove_dir_all(home.root()).unwrap();
}

#[test]
fn the_first_strands_activity_after_a_ping_writes_it_and_a_later_one_writes_nothing() {
    let home = fresh_home();
    let mut usage = UsageState::load(home.clone(), ON);

    usage.integration_activity(Integration::Strands).unwrap();
    assert_eq!(
        file(&home)["integrations_since_ping"],
        serde_json::json!(["strands"])
    );
    assert_eq!(file(&home)["v"], 1, "the key keeps the version of the file");

    // A file that the next activity does not touch keeps this text.
    write_file(
        &home,
        r#"{"v":1,"analytics":"on","integrations_since_ping":["strands"],"start_at":9}"#,
    );
    usage.integration_activity(Integration::Strands).unwrap();
    assert_eq!(
        file(&home)["start_at"],
        9,
        "a later activity writes nothing"
    );
}

#[test]
fn a_langgraph_activity_is_recorded_by_name() {
    let home = fresh_home();
    let mut usage = UsageState::load(home.clone(), ON);

    usage.integration_activity(Integration::Langgraph).unwrap();

    assert_eq!(
        file(&home)["integrations_since_ping"],
        serde_json::json!(["langgraph"])
    );
}

#[test]
fn a_strands_activity_while_off_writes_nothing() {
    for environment in [DO_NOT_TRACK, CI] {
        let home = fresh_home();
        let mut usage = UsageState::load(home.clone(), environment);

        usage.integration_activity(Integration::Strands).unwrap();

        assert_eq!(file(&home).get("integrations_since_ping"), None);
    }
    let home = fresh_home();
    let mut usage = UsageState::load(home.clone(), ON);
    usage.report(ON, Some(Analytics::Off)).unwrap();

    usage.integration_activity(Integration::Strands).unwrap();

    assert_eq!(file(&home).get("integrations_since_ping"), None);
}

#[test]
fn a_file_without_integrations_since_ping_reads_and_a_file_with_it_keeps_v_1() {
    let home = fresh_home();
    write_file(&home, r#"{"v":1,"analytics":"on","next_send_at":5}"#);
    let Stored::Record(record) = read(&home) else {
        panic!("a file without the key reads");
    };
    assert!(record.integrations_since_ping.is_empty());

    write_file(
        &home,
        r#"{"v":1,"analytics":"on","next_send_at":5,"integrations_since_ping":["strands"]}"#,
    );
    let Stored::Record(record) = read(&home) else {
        panic!("a file with the key reads");
    };
    assert_eq!(
        record.integrations_since_ping,
        [Integration::Strands].into()
    );
}

#[test]
fn turning_off_forgets_the_strands_activity_so_an_enable_does_not_report_it() {
    for (label, turn_off) in [
        ("disable", (ON, Some(Analytics::Off))),
        ("DO_NOT_TRACK", (DO_NOT_TRACK, None)),
        ("CI", (CI, None)),
    ] {
        let home = fresh_home();
        let mut usage = UsageState::load(home.clone(), ON);
        usage.integration_activity(Integration::Strands).unwrap();
        assert_eq!(
            file(&home)["integrations_since_ping"],
            serde_json::json!(["strands"]),
            "{label}"
        );

        let (environment, set) = turn_off;
        usage.report(environment, set).unwrap();
        assert_eq!(file(&home).get("integrations_since_ping"), None, "{label}");

        usage.report(ON, Some(Analytics::On)).unwrap();
        assert_eq!(usage.recorded(), Recorded::ON, "{label}");
        assert_eq!(file(&home).get("integrations_since_ping"), None, "{label}");
    }
}

#[test]
fn turning_off_keeps_the_ping_schedule() {
    let home = fresh_home();
    write_file(
        &home,
        r#"{"v":1,"analytics":"on","next_send_at":5,"integrations_since_ping":["strands"]}"#,
    );
    let mut usage = UsageState::load(home.clone(), ON);

    usage.report(ON, Some(Analytics::Off)).unwrap();

    assert_eq!(file(&home)["next_send_at"], 5);
    assert_eq!(file(&home).get("integrations_since_ping"), None);
}
