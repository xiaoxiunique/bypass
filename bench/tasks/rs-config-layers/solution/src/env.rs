//! `APP_SERVER__PORT=9000` sets `server.port`: the `APP_` prefix is dropped,
//! `__` separates key segments, names are lower-cased. Other variables are
//! not configuration.
use crate::Config;

pub fn parse(vars: &[(&str, &str)]) -> Config {
    vars.iter()
        .filter_map(|(k, v)| Some((k.strip_prefix("APP_")?.to_lowercase().replace("__", "."), v.to_string())))
        .collect()
}
