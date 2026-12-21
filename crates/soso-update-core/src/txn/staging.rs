//! Safe naming contract for updater-owned pre-publication staging directories.

/// Accept only the exact transaction-id prefix and positive process-id form
/// emitted by soso-update. This is a name check, not authorization by itself.
pub fn valid_temp_name(name: &str) -> bool {
    let Some((id, pid)) = name.split_once('-') else { return false; };
    if id.len() != 16
        || !id.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        || pid.is_empty()
    {
        return false;
    }
    let mut value = 0u64;
    for byte in pid.bytes() {
        if !byte.is_ascii_digit() {
            return false;
        }
        let Some(next) = value.checked_mul(10).and_then(|n| n.checked_add((byte - b'0') as u64)) else {
            return false;
        };
        value = next;
    }
    value > 0
}

#[cfg(test)]
mod tests {
    use super::valid_temp_name;

    #[test]
    fn only_generated_transaction_pid_names_are_recoverable() {
        assert!(valid_temp_name("0123456789abcdef-1"));
        assert!(valid_temp_name("fedcba9876543210-4294967295"));
        assert!(!valid_temp_name("0123456789abcdef-0"));
        assert!(!valid_temp_name("0123456789abcdef-x"));
        assert!(!valid_temp_name("0123456789abcde-1"));
        assert!(!valid_temp_name("0123456789ABCDEf-1"));
        assert!(!valid_temp_name("../0123456789abcdef-1"));
        assert!(!valid_temp_name("0123456789abcdef-1-extra"));
        assert!(!valid_temp_name("0123456789abcdef-999999999999999999999999"));
    }
}
