use std::cmp::Ordering;

/// Asserts that WGSL float literals fit within strict `f32::MAX` before rounding.
/// Accepts decimal and hexadecimal WGSL literals, including abstract floats.
pub fn assert_wgsl_float_literals_fit_f32(name: &str, mut wgsl: &str) {
    while let Some(&first) = wgsl.as_bytes().first() {
        if wgsl.starts_with("//") {
            wgsl = wgsl.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(rest) = wgsl.strip_prefix("/*") {
            wgsl = skip_block_comment(rest);
        } else if first.is_ascii_digit()
            || (first == b'.' && wgsl.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
        {
            let (len, fits) = number(wgsl);
            assert!(
                fits,
                "{name}: WGSL float literal {:?} exceeds strict f32::MAX",
                &wgsl[..len],
            );
            wgsl = &wgsl[len..];
        } else {
            let rest = wgsl.trim_start_matches(|ch: char| ch.is_alphanumeric() || ch == '_');
            wgsl = if rest.len() < wgsl.len() {
                rest
            } else {
                &wgsl[wgsl.chars().next().unwrap().len_utf8()..]
            };
        }
    }
}

fn skip_block_comment(mut rest: &str) -> &str {
    let mut depth = 1;
    while let Some(index) = rest.find(['/', '*']) {
        rest = match &rest[index..] {
            tail if tail.starts_with("/*") => {
                depth += 1;
                &tail[2..]
            }
            tail if tail.starts_with("*/") => {
                depth -= 1;
                if depth == 0 {
                    return &tail[2..];
                }
                &tail[2..]
            }
            tail => &tail[1..],
        };
    }
    ""
}

fn number(source: &str) -> (usize, bool) {
    let (radix, digits) = source
        .strip_prefix("0x")
        .or_else(|| source.strip_prefix("0X"))
        .map_or((10, source), |rest| (16, rest));
    let is_digit = |ch: char| ch.is_digit(radix);
    let rest = digits.trim_start_matches(is_digit);
    let whole = &digits[..digits.len() - rest.len()];
    let (fraction, rest, has_point) = if let Some(after_point) = rest.strip_prefix('.') {
        let rest = after_point.trim_start_matches(is_digit);
        (&after_point[..after_point.len() - rest.len()], rest, true)
    } else {
        ("", rest, false)
    };
    let marker = if radix == 16 { ['p', 'P'] } else { ['e', 'E'] };
    let (exponent, rest, has_exponent) = if let Some(after_marker) = rest.strip_prefix(marker) {
        let unsigned = after_marker
            .strip_prefix(['+', '-'])
            .unwrap_or(after_marker);
        let rest = unsigned.trim_start_matches(|ch: char| ch.is_ascii_digit());
        let exponent = &after_marker[..after_marker.len() - rest.len()];
        // Exponents outside i64 already determine the range of a nonzero significand.
        let value = exponent.parse::<i64>().unwrap_or_else(|_| {
            if exponent.starts_with('-') {
                i64::MIN
            } else {
                i64::MAX
            }
        });
        (value, rest, true)
    } else {
        (0, rest, false)
    };
    let float_suffix = (radix == 10 || has_exponent) && rest.starts_with(['f', 'h']);
    let length = source.len() - rest.len() + usize::from(float_suffix);
    if !has_point && !has_exponent && !float_suffix {
        return (length, true);
    }
    let significand = format!("{whole}{fraction}");
    let normalized = significand.trim_start_matches('0');
    if normalized.is_empty() {
        return (length, true);
    }
    let place = whole.len() as i64 - (significand.len() - normalized.len()) as i64 - 1;
    let fits = if radix == 10 {
        const MAX: &str = "340282346638528859811704183484516925440";
        match exponent.saturating_add(place).cmp(&(MAX.len() as i64 - 1)) {
            Ordering::Less => true,
            Ordering::Equal => normalized.trim_end_matches('0') <= MAX.trim_end_matches('0'),
            Ordering::Greater => false,
        }
    } else {
        // f32::MAX has 24 consecutive one bits starting at binary exponent 127.
        let mut nibbles = normalized.chars().map(|ch| ch.to_digit(16).unwrap());
        let leading = nibbles.next().unwrap();
        let high_bit = leading.ilog2();
        let power = exponent.saturating_add(4 * place + i64::from(high_bit));
        let bits = (0..=high_bit)
            .rev()
            .map(|shift| leading & (1 << shift) != 0)
            .chain(
                nibbles
                    .flat_map(|nibble| (0..4).rev().map(move |shift| nibble & (1 << shift) != 0)),
            );
        power < 127
            || (power == 127
                && bits
                    .zip(std::iter::repeat_n(true, 24).chain(std::iter::repeat(false)))
                    .find_map(|(bit, max)| (bit != max).then_some(bit))
                    != Some(true))
    };
    (length, fits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_float_literals_before_rounding() {
        for literal in [
            "340282346638528859811704183484516925440f",
            "0x1.fffffep127",
            ".3e39",
            "0x10p-999",
        ] {
            assert!(number(literal).1, "{literal}");
        }
        for literal in [
            "340282346638528859811704183484516925441f",
            "0x1.fffffe00001p127",
            ".4e39",
            "0x1p128",
        ] {
            assert!(!number(literal).1, "{literal}");
        }
        assert_wgsl_float_literals_fit_f32(
            "comments",
            "a123 /* /* nested */ 1e99 */ // 1e99\n.3e39",
        );
    }
}
