pub(super) fn parse(input: &str) -> Result<Box<[u8]>, &'static str> {
    const INVALID: &str = "Invalid hex escape code encountered in string -> blob conversion";
    let mut bytes = Vec::with_capacity(input.len());
    let mut chars = input.bytes();
    while let Some(b) = chars.next() {
        match b {
            b'\\' => {
                let (Some(b'x'), Some(hi), Some(lo)) = (chars.next(), chars.next(), chars.next())
                else {
                    return Err(INVALID);
                };
                let digit = |c| char::from(c).to_digit(16).ok_or(INVALID);
                bytes.push((digit(hi)? * 16 + digit(lo)?) as u8);
            }
            0..=127 => bytes.push(b),
            _ => return Err("Non-ASCII bytes in BLOB must be escaped as \\xHH"),
        }
    }
    Ok(bytes.into())
}
