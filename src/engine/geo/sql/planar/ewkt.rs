//! The precision applies to the shortest decimal representation of a
//! coordinate. Rounding the binary float directly changes decimal ties.
use super::*;
use std::fmt::Write;

pub(in crate::engine::geo::sql) fn number(out: &mut String, value: f64, precision: u32) {
    if value == 0.0 {
        out.push('0');
        return;
    }
    let mut buffer = ryu::Buffer::new();
    let text = buffer.format_finite(value.abs());
    let (mantissa, mut power) = match text.split_once('e') {
        Some((m, e)) => (m, e.parse::<i32>().expect("finite decimal exponent")),
        None => (text, 0),
    };
    let mut digits = 0u64;
    if let Some((_, fraction)) = mantissa.split_once('.') {
        power -= fraction.len() as i32;
    }
    for byte in mantissa.bytes().filter(u8::is_ascii_digit) {
        digits = 10 * digits + u64::from(byte - b'0');
    }
    // Keep the exponent selected before rounding, even if rounding
    // carries the mantissa to 10.
    let exponent = if value.abs() <= 1e-8 || value.abs() >= 1e15 {
        let exp = power + digits.ilog10() as i32;
        power -= exp;
        Some(exp)
    } else {
        None
    };
    let discard = (-power - precision as i32).max(0) as u32;
    if discard > digits.ilog10() + 1 {
        out.push('0');
        return;
    }
    if discard > 0 {
        let divisor = 10u64.pow(discard);
        let rest = digits % divisor;
        digits /= divisor;
        if rest > divisor / 2 || (rest == divisor / 2 && digits % 2 != 0) {
            digits += 1;
        }
        power += discard as i32;
    }
    if digits == 0 {
        out.push('0');
        return;
    }
    if value.is_sign_negative() {
        out.push('-');
    }
    while power < 0 && digits % 10 == 0 {
        digits /= 10;
        power += 1;
    }
    let mut buf = itoa::Buffer::new();
    let s = buf.format(digits);
    let point = s.len() as i32 + power;
    if point <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-point) as usize));
        out.push_str(s);
    } else if power >= 0 {
        out.push_str(s);
        out.extend(std::iter::repeat_n('0', power as usize));
    } else {
        out.push_str(&s[..point as usize]);
        out.push('.');
        out.push_str(&s[point as usize..]);
    }
    if let Some(exp) = exponent {
        let _ = write!(out, "e{exp:+}");
    }
}

pub(super) fn format(g: &Geom, digits: i32) -> Result<String, QueryError> {
    use crate::engine::cancel::check_cancelled;
    check_cancelled()?;
    // f64 has at most 17 significant decimal digits. Fixed notation
    // can additionally have seven leading fractional zeroes.
    let precision = digits.clamp(0, 24) as u32;
    let mut n = 0;
    let mut status = Ok(());
    let result = wodenbase_geo::wkt::write_wkt_with(g, |out, x| {
        if n % 4096 == 0 && status.is_ok() {
            status = check_cancelled();
        }
        n += 1;
        if status.is_ok() {
            number(out, x, precision);
        }
    });
    status?;
    check_cancelled()?;
    Ok(result)
}
