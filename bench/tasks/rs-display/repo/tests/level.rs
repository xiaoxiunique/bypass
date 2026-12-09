use level::Level;
use std::str::FromStr;

#[test]
fn round_trip() {
    for (l, s) in [(Level::Debug, "debug"), (Level::Info, "info"), (Level::Warn, "warn"), (Level::Error, "error")] {
        assert_eq!(l.to_string(), s);
        assert_eq!(Level::from_str(s), Ok(l));
        assert_eq!(s.to_uppercase().parse::<Level>(), Ok(l));
    }
    assert!("verbose".parse::<Level>().is_err());
    assert!(Level::Warn > Level::Info);
}
