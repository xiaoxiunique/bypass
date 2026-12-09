//! `APP_SERVER__PORT=9000` sets `server.port`: the `APP_` prefix is dropped,
//! `__` separates key segments, names are lower-cased.
use crate::Config;

pub fn parse(vars: &[(&str, &str)]) -> Config {
    vars.iter()
        .map(|(k, v)| {
            let name = k.strip_prefix("APP_").unwrap_or(k);
            (name.to_lowercase().replace("__", "."), v.to_string())
        })
        .collect()
}
