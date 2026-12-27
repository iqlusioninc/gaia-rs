//! Go's `fmt.Sprintf` for a text that is no format, but used as one.

/// `Sprintf(format)`, without anything to put into it.
pub(super) fn without_arguments(format: &str) -> String {
    let mut out = String::new();
    let mut rest = format;
    while let Some((before, verb)) = rest.split_once('%') {
        out.push_str(before);
        rest = verb.trim_start_matches(['#', '0', '+', '-', ' ']);
        let mut has_index = false;
        let mut after_index = skip_index(&mut rest, &mut has_index);
        if let Some(after) = rest.strip_prefix('*') {
            out.push_str("%!(BADWIDTH)");
            rest = after;
            after_index = false;
        } else {
            skip_number(&mut rest);
        }
        // Go does not look for a precision in a point at the end.
        if let Some(after) = rest.strip_prefix('.').filter(|after| !after.is_empty()) {
            rest = after;
            after_index = skip_index(&mut rest, &mut has_index);
            if let Some(after) = rest.strip_prefix('*') {
                out.push_str("%!(BADPREC)");
                rest = after;
                after_index = false;
            } else {
                skip_number(&mut rest);
            }
        }
        if !after_index {
            skip_index(&mut rest, &mut has_index);
        }
        let mut chars = rest.chars();
        let Some(verb) = chars.next() else {
            out.push_str("%!(NOVERB)");
            break;
        };
        rest = chars.as_str();
        if verb == '%' {
            out.push('%');
        } else {
            let problem = if has_index { "BADINDEX" } else { "MISSING" };
            out.push_str(&format!("%!{verb}({problem})"));
        }
    }
    out.push_str(rest);
    out
}

/// `argNumber`: skips an index like `[1]`. Whether it was one.
fn skip_index(rest: &mut &str, has_index: &mut bool) -> bool {
    let Some(inside) = rest.strip_prefix('[') else {
        return false;
    };
    *has_index = true;
    // Go only looks for the end if at least three bytes are left.
    let closed = inside.split_once(']').filter(|_| rest.len() >= 3);
    let Some((index, after)) = closed else {
        *rest = inside;
        return false;
    };
    *rest = after;
    let mut digits = index;
    skip_number(&mut digits) && digits.is_empty()
}

/// `parsenum`: skips a number, or everything if it is too large. Whether there
/// was one.
fn skip_number(rest: &mut &str) -> bool {
    let mut number = 0u32;
    let mut is_number = false;
    while let Some(digit) = rest.bytes().next().filter(u8::is_ascii_digit) {
        if number > 1_000_000 {
            *rest = "";
            return false;
        }
        number = number * 10 + u32::from(digit - b'0');
        is_number = true;
        *rest = &rest[1..];
    }
    is_number
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    #[test]
    fn formats_as_go_does() {
        let cases = include_str!("../../testdata/formats.json");
        let cases: Vec<(String, String)> = serde_json::from_str(cases).unwrap();
        assert!(cases.len() > 1000);
        for (format, expected) in cases {
            assert_eq!(super::without_arguments(&format), expected, "{format:?}");
        }
    }
}
