use layers::{load, load_with_overrides};

#[test]
fn other_environment_variables_are_ignored() {
    let c = load("", &[("PATH", "/usr/bin"), ("HOME", "/root"), ("APP_LOG__LEVEL", "debug"), ("APPLE", "x")]).unwrap();
    assert_eq!(c["log.level"], "debug");
    assert!(!c.contains_key("path") && !c.contains_key("home") && !c.contains_key("apple"), "{c:?}");
    assert_eq!(c.len(), 3, "{c:?}");
}

#[test]
fn single_underscores_stay_in_a_segment() {
    let c = load("", &[("APP_SERVER__READ_TIMEOUT", "5s")]).unwrap();
    assert_eq!(c["server.read_timeout"], "5s");
}

#[test]
fn overrides_win_over_everything() {
    let c = load_with_overrides("[server]\nport = 9000\n", &[("APP_SERVER__PORT", "9100")], &["server.port=9200", " log.level = warn "]).unwrap();
    assert_eq!(c["server.port"], "9200");
    assert_eq!(c["log.level"], "warn");
    assert_eq!(c["server.host"], "127.0.0.1");
}

#[test]
fn override_values_may_contain_equals() {
    let c = load_with_overrides("", &[], &["db.url=postgres://u@h/db?sslmode=require"]).unwrap();
    assert_eq!(c["db.url"], "postgres://u@h/db?sslmode=require");
}

#[test]
fn bad_overrides_are_errors() {
    assert_eq!(load_with_overrides("", &[], &["nonsense"]), Err("bad override: nonsense".to_string()));
    assert_eq!(load_with_overrides("", &[], &["=x"]), Err("bad override: =x".to_string()));
}

#[test]
fn file_errors_still_come_first() {
    assert!(load_with_overrides("[a]\nb\n", &[], &["x=1"]).unwrap_err().starts_with("line 2"));
}

#[test]
fn no_overrides_is_load() {
    let file = "[server]\nhost = ::1\n";
    let vars = [("APP_LOG__LEVEL", "trace")];
    assert_eq!(load_with_overrides(file, &vars, &[]), load(file, &vars));
}
