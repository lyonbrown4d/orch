//! Convert human-readable requests to integer scheduling units.
fn integer(s: &str) -> Option<u64> {
    if s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

pub(super) fn cpu(value: &str) -> Result<u64, String> {
    let s = value.trim();
    let result = if let Some(m) = s.strip_suffix('m') {
        integer(m)
    } else {
        let (cores, fraction) = s.split_once('.').unwrap_or((s, ""));
        if fraction.len() > 3 || s.ends_with('.') {
            return Err("use up to three fractional CPU digits".into());
        }
        let millis = integer(&format!("{fraction:0<3}"));
        integer(cores)
            .and_then(|n| n.checked_mul(1000))
            .and_then(|n| n.checked_add(millis?))
    };
    result
        .filter(|n| *n > 0)
        .ok_or_else(|| "CPU must be a positive core or millicore count".into())
}

pub(super) fn memory(value: &str) -> Result<u64, String> {
    let s = value.trim();
    let end = s.bytes().take_while(u8::is_ascii_digit).count();
    let scale = match s[end..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "ki" | "kib" => 1024,
        "m" | "mi" | "mib" => 1024 * 1024,
        "g" | "gi" | "gib" => 1024 * 1024 * 1024,
        "kb" => 1000,
        "mb" => 1_000_000,
        "gb" => 1_000_000_000,
        _ => return Err("unknown memory unit, e.g. 512Mi or 2Gi".into()),
    };
    integer(&s[..end])
        .and_then(|n| n.checked_mul(scale))
        .filter(|n| *n > 0)
        .ok_or_else(|| "memory must be a positive integer byte quantity".into())
}

pub(super) fn pair(s: &str) -> Result<(u64, u64), String> {
    let (c, m) = s.split_once('/').ok_or("resources requires CPU/MEMORY")?;
    Ok((cpu(c)?, memory(m)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quantities_are_exact() {
        assert_eq!(pair("1.25/2Gi").unwrap(), (1250, 2_147_483_648));
        assert_eq!(pair("125m/2MB").unwrap(), (125, 2_000_000));
        for s in ["-1/8", "0.0005/128Mi", "1/18446744073709551615Gi", "10/"] {
            assert!(pair(s).is_err());
        }
    }
}
