//! Line diffs of what write and edit changed, for the UI only (they go in
//! tool metadata, never to the model).

use serde_json::{json, Value};

const MAX_ROWS: usize = 200;

/// Hunks of `old` → `new` with `context` lines around each change, as
/// `[kind, line, text]` rows: kind is "-", "+" or " ", line is the old
/// line number for "-" and the new one otherwise. Gaps are `["…", 0, ""]`.
pub fn diff(old: &str, new: &str, context: usize) -> Value {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..].iter().rev().zip(b[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    // (kind, old index, new index) for the whole file.
    let mut ops: Vec<(char, usize, usize)> = (0..pre).map(|i| (' ', i, i)).collect();
    for (k, i, j) in middle(am, bm) {
        ops.push((k, pre + i, pre + j));
    }
    ops.extend((0..suf).map(|k| (' ', a.len() - suf + k, b.len() - suf + k)));

    let changed: Vec<usize> = ops.iter().enumerate().filter(|(_, o)| o.0 != ' ').map(|(i, _)| i).collect();
    let keep = |i: usize| changed.iter().any(|&c| i + context >= c && i <= c + context);
    let mut rows = Vec::new();
    let mut last: Option<usize> = None;
    for (i, &(k, oi, ni)) in ops.iter().enumerate() {
        if !keep(i) {
            continue;
        }
        if last.is_some_and(|l| l + 1 != i) {
            rows.push(json!(["…", 0, ""]));
        }
        last = Some(i);
        let (line, text) = if k == '-' { (oi + 1, a[oi]) } else { (ni + 1, b[ni]) };
        rows.push(json!([k.to_string(), line, text]));
    }
    // A UI shows a screenful; a huge new file need not ride along whole.
    rows.truncate(MAX_ROWS);
    Value::Array(rows)
}

/// The changed middle: an LCS diff when small enough, else all of `a`
/// removed and all of `b` added.
fn middle(a: &[&str], b: &[&str]) -> Vec<(char, usize, usize)> {
    let (n, m) = (a.len(), b.len());
    // The table is (n+1)·(m+1) cells: bound that, not n·m (0 when a side is empty).
    if (n + 1).saturating_mul(m + 1) > 4_000_000 {
        let mut v: Vec<(char, usize, usize)> = (0..n).map(|i| ('-', i, 0)).collect();
        v.extend((0..m).map(|j| ('+', n, j)));
        return v;
    }
    // lcs[i][j]: LCS length of a[i..] and b[j..].
    let mut lcs = vec![0u32; (n + 1) * (m + 1)];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * (m + 1) + j] = if a[i] == b[j] { lcs[(i + 1) * (m + 1) + j + 1] + 1 } else { lcs[(i + 1) * (m + 1) + j].max(lcs[i * (m + 1) + j + 1]) };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            out.push((' ', i, j));
            i += 1;
            j += 1;
        } else if i < n && (j == m || lcs[(i + 1) * (m + 1) + j] >= lcs[i * (m + 1) + j + 1]) {
            out.push(('-', i, j));
            i += 1;
        } else {
            out.push(('+', i, j));
            j += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(v: &Value) -> Vec<String> {
        v.as_array().unwrap().iter().map(|r| format!("{}{} {}", r[0].as_str().unwrap(), r[1], r[2].as_str().unwrap())).collect()
    }

    #[test]
    fn hunks_with_context_and_gaps() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let new = "a\nB\nc\nd\ne\nf\ng\nH\nI\n";
        assert_eq!(rows(&diff(old, new, 1)), [" 1 a", "-2 b", "+2 B", " 3 c", "…0 ", " 7 g", "-8 h", "+8 H", "+9 I"]);
    }

    #[test]
    fn new_file_is_all_added() {
        assert_eq!(rows(&diff("", "x\ny\n", 3)), ["+1 x", "+2 y"]);
    }

    #[test]
    fn interleaved_changes_keep_common_lines() {
        assert_eq!(rows(&diff("a\nb\nc\n", "a\nx\nb\ny\nc\n", 0)), ["+2 x", "…0 ", "+4 y"]);
    }
}
