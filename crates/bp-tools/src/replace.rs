//! OpenCode's edit replacer chain, ported line for line from
//! `packages/opencode/src/tool/edit.ts` (v1, MIT). Each replacer yields
//! candidate spans of `content` that `find` may have meant; `replace` takes
//! the first candidate that occurs exactly once.

// Index loops kept as in the original, to keep the port easy to diff.
#![allow(clippy::needless_range_loop)]

const SINGLE_CANDIDATE_SIMILARITY_THRESHOLD: f64 = 0.65;
const MULTIPLE_CANDIDATES_SIMILARITY_THRESHOLD: f64 = 0.65;

pub const ERR_IDENTICAL: &str = "No changes to apply: oldString and newString are identical.";
pub const ERR_EMPTY_OLD: &str =
    "oldString cannot be empty when editing an existing file. Provide the exact text to replace, or use write for an intentional full-file replacement.";
pub const ERR_NOT_FOUND: &str =
    "Could not find oldString in the file. It must match exactly, including whitespace, indentation, and line endings.";
pub const ERR_MULTIPLE: &str =
    "Found multiple matches for oldString. Provide more surrounding context to make the match unique.";
pub const ERR_DISPROPORTIONATE: &str = "Refusing replacement because the matched span is much larger than oldString. Re-read the file and provide the full exact oldString for the intended replacement.";

/// JS `String.prototype.trim`: Unicode whitespace plus BOM.
fn trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() || b.is_empty() {
        return a.len().max(b.len());
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Byte span of lines `start..=end` within `content` (split on `\n`).
fn line_span<'a>(content: &'a str, lines: &[&str], start: usize, end: usize) -> &'a str {
    let mut from = 0;
    for l in &lines[..start] {
        from += l.len() + 1;
    }
    let mut to = from;
    for (k, l) in lines.iter().enumerate().take(end + 1).skip(start) {
        to += l.len();
        if k < end {
            to += 1;
        }
    }
    &content[from..to]
}

pub fn simple(_content: &str, find: &str) -> Vec<String> {
    vec![find.to_string()]
}

pub fn line_trimmed(content: &str, find: &str) -> Vec<String> {
    let original: Vec<&str> = content.split('\n').collect();
    let mut search: Vec<&str> = find.split('\n').collect();
    if search.last() == Some(&"") {
        search.pop();
    }
    let mut out = Vec::new();
    if search.is_empty() || search.len() > original.len() {
        return out;
    }
    for i in 0..=original.len() - search.len() {
        if (0..search.len()).all(|j| trim(original[i + j]) == trim(search[j])) {
            out.push(line_span(content, &original, i, i + search.len() - 1).to_string());
        }
    }
    out
}

fn middle_similarity(original: &[&str], search: &[&str], start: usize, actual: usize, early_exit: bool) -> f64 {
    let block = search.len();
    let lines_to_check = (block as isize - 2).min(actual as isize - 2);
    if lines_to_check <= 0 {
        return 1.0;
    }
    let n = lines_to_check as f64;
    let mut sim = 0.0;
    let mut j = 1;
    while j < block - 1 && j < actual - 1 {
        let o = trim(original[start + j]);
        let s = trim(search[j]);
        let max_len = char_len(o).max(char_len(s));
        if max_len != 0 {
            let d = levenshtein(o, s) as f64;
            if early_exit {
                sim += (1.0 - d / max_len as f64) / n;
                if sim >= SINGLE_CANDIDATE_SIMILARITY_THRESHOLD {
                    break;
                }
            } else {
                sim += 1.0 - d / max_len as f64;
            }
        }
        j += 1;
    }
    if early_exit { sim } else { sim / n }
}

pub fn block_anchor(content: &str, find: &str) -> Vec<String> {
    let original: Vec<&str> = content.split('\n').collect();
    let mut search: Vec<&str> = find.split('\n').collect();
    if search.last() == Some(&"") {
        search.pop();
    }
    if search.len() < 3 {
        return vec![];
    }
    let first = trim(search[0]);
    let last = trim(search[search.len() - 1]);
    let block = search.len();
    let max_delta = 1.max(block / 4);

    let mut candidates = Vec::new();
    for i in 0..original.len() {
        if trim(original[i]) != first {
            continue;
        }
        for j in i + 2..original.len() {
            if trim(original[j]) == last {
                let actual = j - i + 1;
                if actual.abs_diff(block) <= max_delta {
                    candidates.push((i, j));
                }
                break;
            }
        }
    }
    if candidates.is_empty() {
        return vec![];
    }
    if candidates.len() == 1 {
        let (s, e) = candidates[0];
        let sim = middle_similarity(&original, &search, s, e - s + 1, true);
        if sim >= SINGLE_CANDIDATE_SIMILARITY_THRESHOLD {
            return vec![line_span(content, &original, s, e).to_string()];
        }
        return vec![];
    }
    let mut best = None;
    let mut max_sim = -1.0;
    for &(s, e) in &candidates {
        let sim = middle_similarity(&original, &search, s, e - s + 1, false);
        if sim > max_sim {
            max_sim = sim;
            best = Some((s, e));
        }
    }
    match best {
        Some((s, e)) if max_sim >= MULTIPLE_CANDIDATES_SIMILARITY_THRESHOLD => {
            vec![line_span(content, &original, s, e).to_string()]
        }
        _ => vec![],
    }
}

fn normalize_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for c in s.chars() {
        if c.is_whitespace() {
            in_ws = true;
        } else {
            if in_ws && !out.is_empty() {
                out.push(' ');
            }
            in_ws = false;
            out.push(c);
        }
    }
    out
}

pub fn whitespace_normalized(content: &str, find: &str) -> Vec<String> {
    let nfind = normalize_ws(find);
    let lines: Vec<&str> = content.split('\n').collect();
    let mut out = Vec::new();
    for line in &lines {
        let nline = normalize_ws(line);
        if nline == nfind {
            out.push(line.to_string());
        } else if nline.contains(&nfind) {
            let words: Vec<&str> = trim(find).split_whitespace().collect();
            if !words.is_empty() {
                let pattern = words.iter().map(|w| regex::escape(w)).collect::<Vec<_>>().join(r"\s+");
                if let Ok(re) = regex::Regex::new(&pattern) {
                    if let Some(m) = re.find(line) {
                        out.push(m.as_str().to_string());
                    }
                }
            }
        }
    }
    let find_lines: Vec<&str> = find.split('\n').collect();
    if find_lines.len() > 1 && find_lines.len() <= lines.len() {
        for i in 0..=lines.len() - find_lines.len() {
            let block = lines[i..i + find_lines.len()].join("\n");
            if normalize_ws(&block) == nfind {
                out.push(block);
            }
        }
    }
    out
}

fn remove_indentation(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let non_empty: Vec<&&str> = lines.iter().filter(|l| !trim(l).is_empty()).collect();
    if non_empty.is_empty() {
        return text.to_string();
    }
    let min = non_empty
        .iter()
        .map(|l| l.chars().take_while(|c| c.is_whitespace()).count())
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(|l| if trim(l).is_empty() { l.to_string() } else { l.chars().skip(min).collect() })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn indentation_flexible(content: &str, find: &str) -> Vec<String> {
    let nfind = remove_indentation(find);
    let lines: Vec<&str> = content.split('\n').collect();
    let n = find.split('\n').count();
    let mut out = Vec::new();
    if n > lines.len() {
        return out;
    }
    for i in 0..=lines.len() - n {
        let block = lines[i..i + n].join("\n");
        if remove_indentation(&block) == nfind {
            out.push(block);
        }
    }
    out
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.peek().copied() {
            Some('n') => {
                it.next();
                out.push('\n')
            }
            Some('t') => {
                it.next();
                out.push('\t')
            }
            Some('r') => {
                it.next();
                out.push('\r')
            }
            Some(q @ ('\'' | '"' | '`' | '\\' | '$')) => {
                it.next();
                out.push(q)
            }
            Some('\n') => {
                it.next();
                out.push('\n')
            }
            _ => out.push('\\'),
        }
    }
    out
}

pub fn escape_normalized(content: &str, find: &str) -> Vec<String> {
    let ufind = unescape(find);
    let mut out = Vec::new();
    if content.contains(&ufind) {
        out.push(ufind.clone());
    }
    let lines: Vec<&str> = content.split('\n').collect();
    let n = ufind.split('\n').count();
    if n <= lines.len() {
        for i in 0..=lines.len() - n {
            let block = lines[i..i + n].join("\n");
            if unescape(&block) == ufind {
                out.push(block);
            }
        }
    }
    out
}

pub fn multi_occurrence(content: &str, find: &str) -> Vec<String> {
    if find.is_empty() {
        return vec![];
    }
    content.matches(find).map(str::to_string).collect()
}

pub fn trimmed_boundary(content: &str, find: &str) -> Vec<String> {
    let t = trim(find);
    if t == find || t.is_empty() {
        return vec![];
    }
    let mut out = Vec::new();
    if content.contains(t) {
        out.push(t.to_string());
    }
    let lines: Vec<&str> = content.split('\n').collect();
    let n = find.split('\n').count();
    if n <= lines.len() {
        for i in 0..=lines.len() - n {
            let block = lines[i..i + n].join("\n");
            if trim(&block) == t {
                out.push(block);
            }
        }
    }
    out
}

pub fn context_aware(content: &str, find: &str) -> Vec<String> {
    let mut find_lines: Vec<&str> = find.split('\n').collect();
    if find_lines.last() == Some(&"") {
        find_lines.pop();
    }
    if find_lines.len() < 3 {
        return vec![];
    }
    let lines: Vec<&str> = content.split('\n').collect();
    let first = trim(find_lines[0]);
    let last = trim(find_lines[find_lines.len() - 1]);
    for i in 0..lines.len() {
        if trim(lines[i]) != first {
            continue;
        }
        for j in i + 2..lines.len() {
            if trim(lines[j]) == last {
                let block = &lines[i..=j];
                if block.len() == find_lines.len() {
                    let mut matching = 0;
                    let mut total = 0;
                    for k in 1..block.len() - 1 {
                        let b = trim(block[k]);
                        let f = trim(find_lines[k]);
                        if !b.is_empty() || !f.is_empty() {
                            total += 1;
                            if b == f {
                                matching += 1;
                            }
                        }
                    }
                    if total == 0 || matching as f64 / total as f64 >= 0.5 {
                        return vec![block.join("\n")];
                    }
                }
                break;
            }
        }
    }
    vec![]
}

type Replacer = fn(&str, &str) -> Vec<String>;

pub const CHAIN: [(&str, Replacer); 9] = [
    ("simple", simple),
    ("line_trimmed", line_trimmed),
    ("block_anchor", block_anchor),
    ("whitespace_normalized", whitespace_normalized),
    ("indentation_flexible", indentation_flexible),
    ("escape_normalized", escape_normalized),
    ("trimmed_boundary", trimmed_boundary),
    ("context_aware", context_aware),
    ("multi_occurrence", multi_occurrence),
];

fn disproportionate(search: &str, old: &str) -> bool {
    let old_lines = old.split('\n').count();
    let search_lines = search.split('\n').count();
    if search_lines >= (old_lines + 3).max(old_lines * 2) {
        return true;
    }
    if old_lines == 1 {
        return false;
    }
    let ol = char_len(trim(old));
    char_len(trim(search)) > (ol + 500).max(ol * 4)
}

pub fn replace(content: &str, old: &str, new: &str, replace_all: bool) -> Result<String, &'static str> {
    if old == new {
        return Err(ERR_IDENTICAL);
    }
    if old.is_empty() {
        return Err(ERR_EMPTY_OLD);
    }
    let mut not_found = true;
    for (_, r) in CHAIN {
        for search in r(content, old) {
            if search.is_empty() {
                continue;
            }
            let Some(idx) = content.find(&search) else { continue };
            not_found = false;
            if disproportionate(&search, old) {
                return Err(ERR_DISPROPORTIONATE);
            }
            if replace_all {
                return Ok(content.replace(&search, new));
            }
            if Some(idx) != content.rfind(&search) {
                continue;
            }
            return Ok(format!("{}{}{}", &content[..idx], new, &content[idx + search.len()..]));
        }
    }
    Err(if not_found { ERR_NOT_FOUND } else { ERR_MULTIPLE })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(c: &str, o: &str, n: &str) -> Result<String, &'static str> {
        replace(c, o, n, false)
    }

    #[test]
    fn exact() {
        assert_eq!(r("a\nb\nc", "b", "B").unwrap(), "a\nB\nc");
    }

    #[test]
    fn identical_and_empty_are_rejected() {
        assert_eq!(r("a", "a", "a"), Err(ERR_IDENTICAL));
        assert_eq!(r("a", "", "b"), Err(ERR_EMPTY_OLD));
    }

    #[test]
    fn not_found_and_ambiguous() {
        assert_eq!(r("abc", "zzz", "y"), Err(ERR_NOT_FOUND));
        assert_eq!(r("x\nx\n", "x", "y"), Err(ERR_MULTIPLE));
        assert_eq!(replace("x\nx\n", "x", "y", true).unwrap(), "y\ny\n");
    }

    #[test]
    fn line_trimmed_tolerates_indentation_and_trailing_space() {
        let c = "fn a() {\n    let x = 1;  \n    let y = 2;\n}\n";
        let out = r(c, "let x = 1;\nlet y = 2;", "let z = 3;").unwrap();
        assert_eq!(out, "fn a() {\nlet z = 3;\n}\n");
        assert_eq!(line_trimmed(c, "let x = 1;\n")[0], "    let x = 1;  ");
    }

    #[test]
    fn block_anchor_accepts_a_close_middle() {
        let c = "start\n  alpha beta\n  gamma\nend\nother";
        let find = "start\n  alpha betta\n  gamma\nend";
        assert_eq!(block_anchor(c, find), vec!["start\n  alpha beta\n  gamma\nend".to_string()]);
    }

    #[test]
    fn block_anchor_rejects_an_unrelated_middle_with_several_candidates() {
        let c = "start\nxxxxxxxxxx\nyyyyyyyyy\nend\nstart\nqqqqqqqqqq\nwwwwwwwww\nend";
        let find = "start\nabc def\nghi jkl\nend";
        assert!(block_anchor(c, find).is_empty());
    }

    #[test]
    fn block_anchor_needs_three_lines() {
        assert!(block_anchor("a\nb", "a\nb").is_empty());
    }

    #[test]
    fn whitespace_normalized_single_and_substring() {
        assert_eq!(whitespace_normalized("let   x =  1;", "let x = 1;"), vec!["let   x =  1;".to_string()]);
        assert_eq!(whitespace_normalized("foo(a,   b) + 1", "a, b"), vec!["a,   b".to_string()]);
    }

    #[test]
    fn indentation_flexible_matches_shifted_block() {
        let c = "    if x {\n        y();\n    }";
        assert_eq!(indentation_flexible(c, "if x {\n    y();\n}"), vec![c.to_string()]);
    }

    #[test]
    fn escape_normalized_unescapes_find() {
        let c = "print(\"a\nb\")";
        assert_eq!(escape_normalized(c, "print(\\\"a\\nb\\\")")[0], c);
    }

    #[test]
    fn trimmed_boundary_only_when_untrimmed() {
        assert!(trimmed_boundary("abc", "abc").is_empty());
        assert_eq!(trimmed_boundary("x abc y", "  abc  ")[0], "abc");
    }

    #[test]
    fn context_aware_needs_half_the_middle() {
        let c = "fn f() {\n  a();\n  b();\n  c();\n}";
        assert_eq!(context_aware(c, "fn f() {\n  a();\n  B();\n  c();\n}"), vec![c.to_string()]);
        assert!(context_aware(c, "fn f() {\n  x();\n  y();\n  c();\n}").is_empty());
    }

    #[test]
    fn multi_occurrence_yields_each() {
        assert_eq!(multi_occurrence("aXbXc", "X").len(), 2);
    }

    #[test]
    fn disproportionate_match_is_refused() {
        let c = "start\n1\n2\n3\n4\n5\n6\n7\nend";
        // Anchors match 9 lines for a 3-line find: delta too big, so no
        // candidate; but a line-trimmed huge span would be refused.
        assert!(disproportionate("a\nb\nc\nd\ne\nf\ng", "a\nb"));
        assert_eq!(r(c, "start\nX\nend", "y"), Err(ERR_NOT_FOUND));
    }

    #[test]
    fn levenshtein_basics() {
        assert_eq!(levenshtein("kitten", "sitting"), 3);
        assert_eq!(levenshtein("", "abc"), 3);
    }

    #[test]
    fn whitespace_only_old_never_matches_empty_string() {
        assert_eq!(replace("abc", "   ", "X", true), Err(ERR_NOT_FOUND));
        assert!(trimmed_boundary("abc", "   ").is_empty());
    }

    #[test]
    fn block_anchor_ignores_trailing_newline_below_three_lines() {
        let c = "a\nunrelated\nb";
        assert!(block_anchor(c, "a\nb\n").is_empty());
        assert!(context_aware(c, "a\nb\n").is_empty());
    }
}
