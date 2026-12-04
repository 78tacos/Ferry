//! The one-time code the new PC shows and the old PC types in: ten characters from an alphabet without look-alikes
//! (no 0/O, 1/I), about 50 bits, shown as "K7QMX-2XRP9". It changes after every wrong attempt.

use rand::Rng;
use rand::rngs::OsRng;

const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// Characters in a generated code.
pub const LENGTH: usize = 10;

/// A fresh random code, in its display form.
pub fn generate() -> String {
    let code: String = (0..LENGTH).map(|_| ALPHABET[OsRng.gen_range(0..ALPHABET.len())] as char).collect();
    display(&code)
}

/// Upper case, separators and spaces removed, so "k7qmx 2xrp9" equals "K7QMX-2XRP9".
pub fn normalize(code: &str) -> String {
    code.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_uppercase).collect()
}

/// "K7QMX-2XRP9" for a ten-character code; other lengths are shown as typed (normalized).
pub fn display(code: &str) -> String {
    let n = normalize(code);
    if n.chars().count() == LENGTH {
        let split: usize = n.char_indices().nth(5).map(|(i, _)| i).unwrap_or(n.len());
        format!("{}-{}", &n[..split], &n[split..])
    } else {
        n
    }
}

/// At least ten letters or digits. Shorter codes could be guessed offline by anyone posing as the new PC, so a code
/// chosen in advance for silent mode must be at least as long as a generated one.
pub fn looks_valid(code: &str) -> bool {
    normalize(code).chars().count() >= LENGTH
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_typed_loosely_and_shown_in_two_halves() {
        let code = generate();
        assert_eq!(code.len(), LENGTH + 1);
        assert_eq!(&code[5..6], "-");
        assert!(normalize(&code).bytes().all(|b| ALPHABET.contains(&b)));
        assert_eq!(normalize("k7qmx 2xrp9"), "K7QMX2XRP9");
        assert_eq!(display("k7qmx2xrp9"), "K7QMX-2XRP9");
        assert_eq!(display("abc"), "ABC");
        assert!(looks_valid("abcde-fghjk"));
        assert!(!looks_valid("abcde-fghj"));
    }
}
