/// Parse "1h30m", "45s", "2m5s" into seconds.
pub fn parse(s: &str) -> Option<u64> {
    let mut total = 0;
    let mut num = 0;
    for c in s.chars() {
        match c {
            '0'..='9' => num = num * 10 + c.to_digit(10)? as u64,
            'h' => total += num * 60,
            'm' => total += num * 60,
            's' => total += num,
            _ => return None,
        }
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn units() {
        assert_eq!(parse("45s"), Some(45));
        assert_eq!(parse("2m5s"), Some(125));
        assert_eq!(parse("1h30m"), Some(5400));
        assert_eq!(parse("10x"), None);
        assert_eq!(parse("5"), None);
        assert_eq!(parse(""), None);
    }
}
