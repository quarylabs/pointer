use std::str::Chars;

pub(super) fn matches(text: &str, pattern: &str) -> bool {
    let mut input = text.chars();
    let mut pattern = pattern.chars();
    let mut star = None;
    while let Some(c) = input.clone().next() {
        let matched = match pattern.next() {
            Some('*') => {
                // Only the latest star needs to grow: it can absorb any extra
                // input an earlier star could have consumed. O(n*m) time, O(1) space.
                star = Some((input.clone(), pattern.clone()));
                continue;
            }
            Some('?') => true,
            Some('\\') => pattern.next() == Some(c),
            Some('[') => match class(&mut pattern, c) {
                Some(found) => found,
                None => return false,
            },
            literal => literal == Some(c),
        };
        if matched {
            input.next();
        } else if let Some((start, suffix)) = &mut star {
            start.next();
            input = start.clone();
            pattern = suffix.clone();
        } else {
            return false;
        }
    }
    pattern.all(|c| c == '*')
}

fn class(pattern: &mut Chars<'_>, c: char) -> Option<bool> {
    let inverted = pattern.as_str().starts_with('!');
    if inverted {
        pattern.next();
    }
    // The first member can be a literal ']', even after '!'.
    let mut lo = pattern.next()?;
    let mut found = false;
    loop {
        let hi = match pattern.as_str().strip_prefix('-') {
            Some(rest) if !rest.starts_with(']') => pattern.nth(1)?,
            _ => lo,
        };
        found |= (lo..=hi).contains(&c);
        lo = pattern.next()?;
        if lo == ']' {
            return Some(found != inverted);
        }
    }
}
