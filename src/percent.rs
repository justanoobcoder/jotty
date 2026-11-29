//! Percent-encoding (`%XX`), as in URLs, `file://` URIs and D-Bus addresses.

/// Decodes the `%XX` escapes of `value`.
pub fn decode(value: &str) -> Result<Vec<u8>, &'static str> {
    const BAD_ESCAPE: &str = "% is not followed by two hex digits";
    let mut out = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [
                bytes.next().ok_or(BAD_ESCAPE)?,
                bytes.next().ok_or(BAD_ESCAPE)?,
            ];
            // from_str_radix alone would accept a sign.
            if !hex.iter().all(u8::is_ascii_hexdigit) {
                return Err(BAD_ESCAPE);
            }
            let hex = std::str::from_utf8(&hex).expect("hex digits are ASCII");
            out.push(u8::from_str_radix(hex, 16).expect("checked as hex digits above"));
        } else {
            out.push(b);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_must_be_hexadecimal() {
        assert_eq!(decode("a%2fb"), Ok(b"a/b".to_vec()));
        assert!(decode("%+f").is_err());
    }
}
