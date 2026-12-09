//! Layered configuration. Later layers win: built-in defaults, then the
//! config file, then `APP_*` environment variables. Keys are dotted
//! (`server.port`).
mod env;
mod file;

use std::collections::BTreeMap;

pub type Config = BTreeMap<String, String>;

pub fn defaults() -> Config {
    [("server.host", "127.0.0.1"), ("server.port", "8080"), ("log.level", "info")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// `vars` are environment variables as (name, value) pairs.
pub fn load(file_text: &str, vars: &[(&str, &str)]) -> Result<Config, String> {
    let mut c = defaults();
    c.extend(file::parse(file_text)?);
    c.extend(env::parse(vars));
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_then_env() {
        let c = load("[server]\nport = 9000\nhost = 0.0.0.0\n", &[("APP_SERVER__PORT", "9100")]).unwrap();
        assert_eq!(c["server.port"], "9100");
        assert_eq!(c["server.host"], "0.0.0.0");
        assert_eq!(c["log.level"], "info");
    }

    #[test]
    fn bad_file_line() {
        assert!(load("[server]\nport\n", &[]).is_err());
    }
}
