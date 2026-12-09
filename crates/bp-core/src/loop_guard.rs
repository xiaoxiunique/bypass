//! Degeneration guard: some models, given a long context, fall into a
//! sampling loop — the reasoning repeats one short phrase for tens of
//! thousands of characters, never calling a tool, and does not recover on
//! its own (deepseek-harness discussion #9716). This watches the streaming
//! text and reports when a short period repeats past a threshold, so the
//! turn can be cut short and re-sampled rather than run until the user
//! stops it.

/// Longest repeating unit treated as a loop (the observed loops cycle on
/// 11–69 characters).
const MAX_PERIOD: usize = 160;
/// Repeats of the unit before it counts as degenerate. The real cases
/// repeated 83–4787 times; structured output (tables, lists) rarely tiles
/// one exact short period this many times.
const MIN_REPEATS: usize = 40;
/// Least length, in characters, of the repeating stretch. A run of one
/// character (a `----` rule, `0x0000…`, `……`) tiles 40 times within a
/// line; the real loops ran 900 characters and more.
const MIN_SPAN: usize = 600;
/// The guard rescans after this many new characters, not on every delta.
const CHECK_EVERY: usize = 48;

/// Watches one stream of text (reasoning or output) for a degenerate loop.
#[derive(Default)]
pub struct Degeneration {
    /// The recent tail, in characters (CJK-safe); older text is dropped.
    tail: std::collections::VecDeque<char>,
    since_check: usize,
    fired: bool,
}

impl Degeneration {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds a chunk; `Some((period, repeats))` once a loop is found (once).
    pub fn push(&mut self, text: &str) -> Option<(usize, usize)> {
        if self.fired {
            return None;
        }
        let cap = MAX_PERIOD * (MIN_REPEATS + 2);
        for c in text.chars() {
            self.tail.push_back(c);
            if self.tail.len() > cap {
                self.tail.pop_front();
            }
            self.since_check += 1;
        }
        if self.since_check < CHECK_EVERY {
            return None;
        }
        self.since_check = 0;
        let hit = degenerate(self.tail.make_contiguous());
        if hit.is_some() {
            self.fired = true;
        }
        hit
    }
}

/// The shortest period (≤ [`MAX_PERIOD`]) whose block repeats at the end of
/// `tail` at least [`MIN_REPEATS`] times over at least [`MIN_SPAN`]
/// characters, with its repeat count.
fn degenerate(tail: &[char]) -> Option<(usize, usize)> {
    let n = tail.len();
    for p in 1..=MAX_PERIOD.min(n / 2) {
        // How many p-blocks at the end are identical, counting backward.
        let mut reps = 1;
        while (reps + 1) * p <= n {
            let hi = n - reps * p;
            if tail[hi - p..hi] == tail[hi..hi + p] {
                reps += 1;
            } else {
                break;
            }
        }
        if reps >= MIN_REPEATS && reps * p >= MIN_SPAN {
            // Prefer the true unit: p=2 of "abab" also tiles, but p=1 would
            // have caught "aaaa"; the first p that clears the bar is shortest.
            return Some((p, reps));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_phrase_repeated_is_caught_and_normal_text_is_not() {
        // The reported loop shape.
        let mut g = Degeneration::new();
        let phrase = "Let me write.\nGo.\nWriting.\nOK.\n";
        let mut hit = None;
        for _ in 0..200 {
            if let Some(h) = g.push(phrase) {
                hit = Some(h);
                break;
            }
        }
        let (p, reps) = hit.expect("a repeated phrase is a loop");
        assert_eq!(p, phrase.chars().count());
        assert!(reps >= MIN_REPEATS);
        // It fires once.
        assert_eq!(g.push(phrase), None);
    }

    #[test]
    fn the_chinese_loop_shape_is_caught() {
        let mut g = Degeneration::new();
        let mut hit = None;
        for _ in 0..200 {
            if let Some(h) = g.push("好。 执行。 （写） ") {
                hit = Some(h);
                break;
            }
        }
        assert!(hit.is_some());
    }

    #[test]
    fn ordinary_reasoning_and_structured_lists_do_not_fire() {
        let mut g = Degeneration::new();
        // Varied prose.
        let prose = "I need to find where the symbol is defined. Let me search the \
                     binary for blr x8 targets and resolve each adrp page before I \
                     decompile the emit routine that writes the 56-byte header. ";
        for _ in 0..80 {
            assert_eq!(g.push(prose), None);
        }
        // A list: lines repeat in shape but differ in content.
        let mut g2 = Degeneration::new();
        for i in 0..500 {
            assert_eq!(g2.push(&format!("- item {i}: 0x{:06x}\n", i * 16)), None);
        }
    }

    #[test]
    fn a_loop_after_normal_reasoning_still_fires() {
        let mut g = Degeneration::new();
        g.push("Here is a long stretch of perfectly ordinary reasoning about the task at hand. ");
        let mut fired = false;
        for _ in 0..200 {
            if g.push("go. ").is_some() {
                fired = true;
                break;
            }
        }
        assert!(fired, "the tail is the loop even after normal text before it");
    }

    #[test]
    fn a_long_run_of_one_character_is_not_a_loop() {
        let lines = [format!("{}\n", "-".repeat(120)), format!("0x{}", "0".repeat(128)), "……".repeat(60), format!("{}\n", "─".repeat(200))];
        for t in lines {
            let mut g = Degeneration::new();
            for ch in t.chars().collect::<Vec<_>>().chunks(7) {
                assert_eq!(g.push(&ch.iter().collect::<String>()), None, "{t}");
            }
        }
    }
}
