//! Text matching helpers shared by every crate that compares names (song versions, substitutes,
//! release radar, headphone models, Last.fm and lyrics titles, CD covers). Look here before writing
//! another "lower-case, letters and digits only" helper; `letters_and_digits_folds_use_text_fold`
//! (app) fails on a copy. Cutting `(…)`/`[…]`/`{…}` parts out of a title is [`without_brackets`],
//! a store's release-format suffix ("OMG - Single", "PULSE - EP") is [`without_format_suffix`].

use unicode_normalization::UnicodeNormalization;

/// Folds `s` to its letters and digits (any script), lower-cased, so case, punctuation and
/// spacing don't matter when two names are compared: `"Love Dive!"` and `"love-dive"` both
/// give `"lovedive"`. Hangul, kana and other scripts are kept as they are.
///
/// The input is NFC-normalised first, so a name decomposed by its tagger (NFD, as macOS writes it)
/// folds to the same key as the composed one: `"Cafe\u{301}"` gives `"café"`, conjoining jamo give
/// Hangul syllables. Keys of NFC text are unchanged by this.
///
/// It does not remove accents or bracketed extras: `versions::song_key` and `releases::release_key`
/// cut bracketed extras with [`without_brackets`] before folding, `substitute` also folds accents
/// first (`plain`).
pub fn fold(s: &str) -> String {
    s.nfc().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// `s` without its bracketed parts: everything inside `(…)`, `[…]` or `{…}`, nested ones included,
/// is dropped with the brackets; a closing bracket without an opener is dropped alone. Nothing else
/// changes (no case or space folding), so `"Song (Live) [2011]"` gives `"Song  "`. The version and
/// release keys use it; `substitute::split_extras` keeps the bracketed parts as extras instead.
pub fn without_brackets(s: &str) -> String {
    let mut base = String::with_capacity(s.len());
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => base.push(c),
            _ => {}
        }
    }
    base
}

/// Album suffixes that only describe the release format (lower case; matched ignoring ASCII case).
const FORMAT_SUFFIXES: &[&str] =
    &[" - single", " - ep", " (single)", " (ep)", " [single]", " [ep]", " - the 1st single"];

/// `album` without a store's release-format suffix: `"OMG - Single"` gives `"OMG"`, `"PULSE - EP"`
/// gives `"PULSE"`. A title with no such suffix, or one that is nothing but the suffix, is returned
/// as it is. Last.fm's album variants and the CD ripper's store names use it.
pub fn without_format_suffix(album: &str) -> &str {
    for suf in FORMAT_SUFFIXES {
        let Some(cut) = album.len().checked_sub(suf.len()) else { continue };
        if album.is_char_boundary(cut) && album[cut..].eq_ignore_ascii_case(suf) {
            let bare = &album[..cut];
            if !bare.trim().is_empty() {
                return bare;
            }
        }
    }
    album
}

#[cfg(test)]
mod tests {
    use super::{fold, without_brackets, without_format_suffix};
    use unicode_normalization::UnicodeNormalization;

    #[test]
    fn fold_keeps_letters_and_digits_of_any_script_in_lower_case() {
        assert_eq!(fold("Love Dive!"), "lovedive");
        assert_eq!(fold("love-dive"), "lovedive");
        assert_eq!(fold("아이유 (IU) 2024"), "아이유iu2024");
        assert_eq!(fold(" - ,. "), "");
    }

    #[test]
    fn fold_is_normalisation_independent() {
        for name in ["아이유", "Café", "Beyoncé – Déjà Vu", "ポップ"] {
            let nfd: String = name.nfd().collect();
            assert_ne!(nfd, name, "the test needs a decomposable name: {name}");
            assert_eq!(fold(&nfd), fold(name), "{name}");
        }
        assert_eq!(fold("Cafe\u{301}"), "café");
        assert_eq!(fold("아이유"), "아이유", "NFC keys are unchanged");
    }

    #[test]
    fn without_brackets_drops_every_bracketed_part_and_keeps_the_rest_as_is() {
        assert_eq!(without_brackets("Song (Live) [2011]"), "Song  ");
        assert_eq!(without_brackets("a (b [c] d) e {f}g"), "a  e g");
        assert_eq!(without_brackets("closer) only"), "closer only");
        assert_eq!(without_brackets("open (never closed"), "open ");
        assert_eq!(without_brackets("러브 다이브 (Love Dive)"), "러브 다이브 ");
    }

    #[test]
    fn without_format_suffix_cuts_only_a_release_format() {
        assert_eq!(without_format_suffix("PULSE - EP"), "PULSE");
        assert_eq!(without_format_suffix("OMG - Single"), "OMG");
        assert_eq!(without_format_suffix("Ditto (Single)"), "Ditto");
        assert_eq!(without_format_suffix("Ditto [EP]"), "Ditto");
        assert_eq!(without_format_suffix("Bang - The 1st Single"), "Bang");
        assert_eq!(without_format_suffix(" - Single"), " - Single", "nothing would be left");
        assert_eq!(without_format_suffix("(EP)"), "(EP)");
        assert_eq!(without_format_suffix("PULSE"), "PULSE");
        assert_eq!(without_format_suffix("Sleep"), "Sleep", "a word ending in ep is not a suffix");
        assert_eq!(without_format_suffix("펄스 - EP"), "펄스");
    }
}
