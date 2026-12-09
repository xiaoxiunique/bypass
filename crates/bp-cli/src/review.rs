//! `/review`: the agent has the oracle (a stronger model) review the
//! uncommitted changes, and reports what holds up. Nothing is changed.

const REVIEW_PROMPT: &str = "Review the code changes in this repository for defects, and change nothing.

Scope: the uncommitted changes — `git status`, `git diff HEAD`, and any untracked files — unless the user says otherwise below (a branch, a commit range, some files).

Hand the review to the oracle (task, subagent_type \"oracle\", run_in_background false): give it the scope and what you know of what the change is for; it reads the diff and the code itself. If there is no oracle subagent, review it yourself the same way.

What to look for: bugs (wrong logic, missed edge cases, errors swallowed or lost, races), security problems, behaviour the change alters without meaning to, tests missing or testing the wrong thing, and code that does not fit the code around it. If REVIEW.md, or a review section in AGENTS.md, exists, its rules come first.

Report only real problems, most severe first, each marked high, medium or low: file:line, what goes wrong and in what case, and the fix in a sentence. Before reporting a finding, check it against the code yourself and drop it if it does not hold. No style preferences, no praise. If nothing holds up, say so. Do not edit any file.";

/// `text` as sent: `/review [notes]` becomes the review request.
pub fn expand(text: &str) -> Option<String> {
    let rest = text.trim().strip_prefix("/review")?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let extra = if rest.trim().is_empty() { String::new() } else { format!("\n\nThe user adds: {}", rest.trim()) };
    Some(format!("<command-name>/review</command-name>\n{REVIEW_PROMPT}{extra}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn slash_review_expands_with_notes() {
        let p = super::expand("/review against main").unwrap();
        assert!(p.starts_with("<command-name>/review</command-name>\nReview the code changes") && p.ends_with("The user adds: against main"));
        assert!(super::expand("/reviewer").is_none());
        assert!(super::expand("/review").unwrap().ends_with("Do not edit any file."));
    }
}
