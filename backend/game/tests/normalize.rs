//! Player input normalisation, masking, claim codes and constants.

use std::collections::HashSet;
use zhi_game::{claim_code, looks_automated, mask_phone, normalize_name, normalize_phone, BURST_GAP_MS, SUSPICIOUS_MS};

fn phone(s: &str) -> Option<String> {
    normalize_phone(s)
}

fn some(s: &str) -> Option<String> {
    Some(s.to_string())
}

#[test]
fn phone_plain_and_formatted() {
    assert_eq!(phone("9876543210"), some("9876543210"));
    assert_eq!(phone("6000000000"), some("6000000000"));
    assert_eq!(phone("98765 43210"), some("9876543210"));
    assert_eq!(phone(" 98 76 54 32 10 "), some("9876543210"));
    assert_eq!(phone("98765-43210"), some("9876543210"));
    assert_eq!(phone("(98765) 43210"), some("9876543210"));
    assert_eq!(phone("\t98765\u{00A0}43210\n"), some("9876543210"));
}

#[test]
fn phone_country_code_and_trunk_prefix() {
    assert_eq!(phone("+919876543210"), some("9876543210"));
    assert_eq!(phone("+91 98765 43210"), some("9876543210"));
    assert_eq!(phone("+91-98765-43210"), some("9876543210"));
    assert_eq!(phone("(+91) 98765 43210"), some("9876543210"));
    assert_eq!(phone("919876543210"), some("9876543210"));
    assert_eq!(phone("91 98765 43210"), some("9876543210"));
    // Leading 0 trunk prefix on 11 digits ("091…" style numbers included).
    assert_eq!(phone("09876543210"), some("9876543210"));
    assert_eq!(phone("09123456789"), some("9123456789"));
    assert_eq!(phone("091234 56789"), some("9123456789"));
    // A 10-digit number that merely starts with 91 is kept as is.
    assert_eq!(phone("9198765432"), some("9198765432"));
}

#[test]
fn phone_rejects() {
    assert_eq!(phone("5876543210"), None, "must start with 6-9");
    assert_eq!(phone("0876543210"), None);
    assert_eq!(phone("+915876543210"), None);
    assert_eq!(phone("987654321"), None, "9 digits");
    assert_eq!(phone("98765432101"), None, "11 digits without leading 0");
    assert_eq!(phone("+9198765432"), None, "+91 then 8 digits");
    assert_eq!(phone("+1 9876543210"), None);
    assert_eq!(phone("0919876543210"), None, "0 + 91 + 10 digits is not one of the allowed forms");
    assert_eq!(phone("+91 09876543210"), None, "only one prefix is stripped");
    assert_eq!(phone("98765.43210"), None);
    assert_eq!(phone("98765o4321"), None);
    assert_eq!(phone("௯௮௭௬௫௪௩௨௧௦"), None, "Tamil digits are not ASCII digits");
    assert_eq!(phone(""), None);
    assert_eq!(phone("   "), None);
    assert_eq!(phone("+91"), None);
}

#[test]
fn name_tamil_and_whitespace() {
    assert_eq!(normalize_name("ஹசிகா"), some("ஹசிகா"));
    assert_eq!(normalize_name("  விகாஷ்   குமார்  "), some("விகாஷ் குமார்"));
    assert_eq!(normalize_name("Vikash\t&\nHasika"), some("Vikash & Hasika"));
    assert_eq!(normalize_name("a\u{0007}b"), some("ab"), "control characters dropped");
    assert_eq!(normalize_name("\u{202E}Hasika\u{200B}"), some("Hasika"), "invisible format characters dropped");
}

#[test]
fn name_strips_angle_brackets() {
    assert_eq!(normalize_name("<b>"), some("b"));
    assert_eq!(normalize_name("<b>Vikash</b>"), some("bVikash/b"));
    assert_eq!(normalize_name("<script>alert(1)</script>"), some("scriptalert(1)/script"));
    assert_eq!(normalize_name("a <> b"), some("a b"));
}

#[test]
fn name_blank_rejected() {
    assert_eq!(normalize_name(""), None);
    assert_eq!(normalize_name("    "), None);
    assert_eq!(normalize_name("\t\n "), None);
    assert_eq!(normalize_name("<>"), None);
    assert_eq!(normalize_name(" < > "), None);
    assert_eq!(normalize_name("\u{0000}\u{0001}"), None);
    assert_eq!(normalize_name("\u{200B}\u{FEFF}"), None);
    assert_eq!(normalize_name("\u{200D}"), None, "only a zero-width joiner is blank");
    assert_eq!(normalize_name("\u{2800}\u{2800}"), None, "braille blanks look empty");
    assert_eq!(normalize_name("\u{FE0F}\u{E0041}\u{E007F}"), None, "variation selectors and tags are invisible");
    assert_eq!(normalize_name("\u{1D173}\u{180E}"), None);
    assert_eq!(normalize_name("Ravi\u{2800}"), some("Ravi"));
    assert_eq!(normalize_name("Ravi \u{2800} Kumar"), some("Ravi Kumar"));
}

#[test]
fn name_length_limit_counts_unicode_chars() {
    let forty = "a".repeat(40);
    assert_eq!(normalize_name(&forty), Some(forty.clone()));
    assert_eq!(normalize_name(&"a".repeat(41)), None);
    // Surrounding whitespace does not count; collapsed inner whitespace counts as one.
    assert_eq!(normalize_name(&format!("   {forty}   ")), Some(forty.clone()));
    let with_space = format!("{}   {}", "a".repeat(20), "b".repeat(19));
    assert_eq!(normalize_name(&with_space).map(|s| s.chars().count()), Some(40));
    let with_space41 = format!("{}   {}", "a".repeat(20), "b".repeat(20));
    assert_eq!(normalize_name(&with_space41), None);
    // Tamil: "ஹசி" is 3 chars (ஹ, ச, ி) but 9 bytes; 13 × 3 + 1 = 40 chars is fine, 41 is not.
    let tamil40 = format!("{}ஹ", "ஹசி".repeat(13));
    assert_eq!(tamil40.chars().count(), 40);
    assert_eq!(normalize_name(&tamil40), Some(tamil40.clone()));
    let tamil41 = format!("{}ஹச", "ஹசி".repeat(13));
    assert_eq!(normalize_name(&tamil41), None);
    // Stripped characters do not count either.
    assert_eq!(normalize_name(&format!("<{forty}>")), Some(forty));
}

#[test]
fn mask_phone_shows_first_and_last_two() {
    assert_eq!(mask_phone("9876543210"), "98••••••10");
    assert_eq!(mask_phone("6000000001"), "60••••••01");
    assert_eq!(mask_phone("12"), "••••••");
    assert_eq!(mask_phone(""), "••••••");
}

#[test]
fn claim_code_shape_and_determinism() {
    const ALPHABET: &str = "ACDFGHJKMNPQRTUVWXY34679";
    let mut seen = HashSet::new();
    let mut used_chars = HashSet::new();
    for i in 0..20_000u64 {
        let seed = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let code = claim_code(seed);
        assert_eq!(code.len(), 6, "{code}");
        assert!(code.chars().all(|c| ALPHABET.contains(c)), "{code}");
        assert_eq!(claim_code(seed), code, "not deterministic");
        used_chars.extend(code.chars());
        seen.insert(code);
    }
    assert_eq!(used_chars.len(), 24, "every alphabet character is used");
    // 24^6 ≈ 191 million codes: 20,000 draws should almost never collide.
    assert!(seen.len() >= 19_990, "{} distinct of 20000", seen.len());
    assert_ne!(claim_code(0), claim_code(1));
    // No ambiguous characters.
    for bad in ['0', 'O', '1', 'I', 'L', 'B', '8', 'S', '5', 'Z', '2'] {
        assert!(!ALPHABET.contains(bad));
    }
}

#[test]
fn claim_code_never_all_digits() {
    // About 1 in 12,000 plain draws is all digits ((5/24)^6), so 300,000 seeds would hit ~25.
    let mut digits_and_letters = (false, false);
    for i in 0..300_000u64 {
        let code = claim_code(i.wrapping_mul(0xD1B5_4A32_D192_ED03) ^ i);
        assert!(code.bytes().any(|b| b.is_ascii_alphabetic()), "all-digit claim code {code} for seed index {i}");
        digits_and_letters.0 |= code.bytes().any(|b| b.is_ascii_digit());
        digits_and_letters.1 |= code.bytes().all(|b| b.is_ascii_alphabetic());
    }
    assert_eq!(digits_and_letters, (true, true), "codes still mix digits and letters");
}

#[test]
fn suspicious_threshold() {
    assert_eq!(SUSPICIOUS_MS, 20_000);
}

#[test]
fn automation_signal() {
    assert_eq!(BURST_GAP_MS, 1_000);
    // Under 20 s in total is always flagged.
    assert!(looks_automated(19_999, &[]));
    assert!(!looks_automated(20_000, &[]));
    // A human pace: seconds between words.
    let human = [6_000, 9_500, 14_000, 14_700, 21_000, 30_000, 33_500, 41_000];
    assert!(!looks_automated(41_000, &human));
    // Two quick pairs are fine (a guest spotted two words at once).
    let pairs = [10_000, 10_400, 20_000, 20_300, 30_000, 36_000, 41_000, 47_000];
    assert!(!looks_automated(47_000, &pairs));
    // Waited 25 s, then 8 words 300 ms apart: flagged although the total is over 20 s.
    let burst: Vec<u64> = (0..8).map(|i| 25_000 + i * 300).collect();
    assert!(looks_automated(27_100, &burst));
    // Most gaps under a second, with a few slow ones mixed in.
    let mostly = [5_000, 5_500, 6_000, 6_600, 20_000, 20_500, 40_000, 41_000];
    assert!(looks_automated(41_000, &mostly));
    // Too few finds to judge the pace.
    assert!(!looks_automated(30_000, &[29_000, 29_500, 30_000]));
    // Out-of-order times (never stored that way) are measured as distances.
    assert!(!looks_automated(60_000, &[50_000, 40_000, 30_000, 20_000, 10_000]));
}
