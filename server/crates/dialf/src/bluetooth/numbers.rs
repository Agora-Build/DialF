//! Phone-number comparison for numbers that arrive over Bluetooth.
//!
//! An iPhone reports a caller in whatever form the network or its contacts gave (national,
//! with or without `+`), while `autoanswer` keys are what a person typed.

/// Digits, plus whether the number was written in full international form. A national number
/// loses its trunk `0` so it can match the international form.
fn digits(s: &str) -> (String, bool) {
    let full = s.trim_start().starts_with('+');
    let d: String = s.chars().filter(char::is_ascii_digit).collect();
    let d = if full { d } else { d.trim_start_matches('0').to_string() };
    (d, full)
}

fn same(a: &str, b: &str) -> bool {
    if a.contains('@') || b.contains('@') {
        return a.eq_ignore_ascii_case(b);
    }
    let ((a, a_full), (b, b_full)) = (digits(a), digits(b));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    if a_full && b_full {
        return false;
    }
    let (short, short_full, long) = if a.len() < b.len() { (a, a_full, b) } else { (b, b_full, a) };
    // 10+ digits and at most a country code of difference, so a short number can't match by tail.
    !short_full && short.len() >= 10 && long.len() - short.len() <= 3 && long.ends_with(&short)
}

/// The one listed number `caller` matches. None, or more than one, means "not ours to answer".
pub fn listed<'a>(caller: &str, list: impl IntoIterator<Item = &'a String>) -> Option<&'a String> {
    let mut found = None;
    for n in list {
        if n == caller {
            return Some(n);
        }
        if same(n, caller) && found.replace(n).is_some() {
            return None;
        }
    }
    found
}

/// The number to dial, without the punctuation people type. Whole phone numbers only: short
/// codes include emergency numbers, and `*`/`#` codes change carrier settings.
pub fn dialable(number: &str) -> Option<String> {
    let n: String = number.chars().filter(|c| !" ()-.".contains(*c)).collect();
    let d = n.strip_prefix('+').unwrap_or(&n);
    ((7..=15).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit())).then_some(n)
}

/// Like [`dialable`], but short codes are fine: texting one is ordinary, and 5 digits is still
/// too long for an emergency number.
pub fn textable(number: &str) -> Option<String> {
    let n: String = number.chars().filter(|c| !" ()-.".contains(*c)).collect();
    let short = (5..7).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit());
    if short { Some(n) } else { dialable(&n) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_caller_matches_the_same_number_written_differently() {
        let list: Vec<String> =
            ["+15551234567", "+447911123456", "someone@example.com"].map(String::from).to_vec();
        for (caller, want) in [
            ("+15551234567", Some(0)),
            ("(555) 123-4567", Some(0)),
            ("1 555 123 4567", Some(0)),
            ("07911 123456", Some(1)),
            ("Someone@example.com", Some(2)),
            ("+15551234568", None),
            ("+445551234567", None), // same tail, other country
            ("1234567", None),       // too short to trust a tail match
            ("", None),
            ("No Caller ID", None),
        ] {
            assert_eq!(listed(caller, &list), want.map(|i: usize| &list[i]), "{caller}");
        }
    }

    #[test]
    fn an_ambiguous_caller_matches_nothing_but_an_exact_one_wins() {
        let list: Vec<String> = ["+15551234567", "+445551234567"].map(String::from).to_vec();
        assert_eq!(listed("5551234567", &list), None);
        let list: Vec<String> = ["+15551234567", "5551234567"].map(String::from).to_vec();
        assert_eq!(listed("5551234567", &list), Some(&list[1]));
    }

    #[test]
    fn only_whole_phone_numbers_are_dialable() {
        assert_eq!(dialable("+1 (555) 123-4567").as_deref(), Some("+15551234567"));
        for bad in ["911", "112", "*21*5551234#", "+1555;1234", "", "+", "555+1234567"] {
            assert_eq!(dialable(bad), None, "{bad}");
            assert_eq!(textable(bad), None, "{bad}");
        }
        assert_eq!(textable("12345").as_deref(), Some("12345"));
        assert_eq!(textable("+12345"), None);
    }
}
