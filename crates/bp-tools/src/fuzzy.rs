//! fzf-style fuzzy matching (nucleo) for `find_file` and "did you mean".

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use std::path::Path;

/// Highest-scoring `candidates` for `query`, best first.
pub fn rank<'a>(query: &str, candidates: impl IntoIterator<Item = &'a str>, limit: usize) -> Vec<(String, u32)> {
    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(String, u32)> = candidates
        .into_iter()
        .filter_map(|c| {
            let s = pattern.score(Utf32Str::new(c, &mut buf), &mut matcher)?;
            Some((c.to_string(), s))
        })
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.len().cmp(&b.0.len())).then(a.0.cmp(&b.0)));
    scored.truncate(limit);
    scored
}

/// Names in `dir` closest to `name`.
pub fn best_names(dir: &Path, name: &str, limit: usize) -> Vec<String> {
    let names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let stem = Path::new(name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if stem.is_empty() {
        return vec![];
    }
    rank(&stem, names.iter().map(String::as_str), limit).into_iter().map(|(n, _)| n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_closer_paths_first() {
        let c = ["src/session_manager.rs", "src/main.rs", "docs/session.md", "tests/sm.rs"];
        let r = rank("session manager", c, 3);
        assert_eq!(r[0].0, "src/session_manager.rs");
        assert!(r.iter().all(|(p, _)| p != "src/main.rs"));
    }
}
