//! Pure UTF-16 diffing for edits the browser applied to the IME mirror.
//!
//! This module has no `web_sys`/wasm dependencies so the arithmetic can be
//! unit tested on native targets. Chiron vendors this crate to carry the
//! selection-bounded diff fix described in `PATCHES.md`.

/// One edit recovered from the hidden input's old and new text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InputEdit {
    /// UTF-16 units removed before the mirror's stored selection.
    pub(crate) removed_before_selection: usize,
    /// UTF-16 units removed after the mirror's stored selection.
    pub(crate) removed_after_selection: usize,
    /// Text inserted between the retained prefix and suffix.
    pub(crate) inserted_text: String,
}

/// Recovers how the browser edited the hidden input.
///
/// `stored_selection` is the pre-edit selection of the mirror, in UTF-16 code
/// units. The browser replaces that selection, so the common prefix cannot
/// extend left of its start and the common suffix cannot extend right of its
/// end. Without that bound, a full-selection replacement sharing a prefix
/// with the old value loses the shared prefix from [`InputEdit::inserted_text`].
///
/// The post-edit caret anchors the suffix when it verifies (the browser leaves
/// it at the end of an IME edit); otherwise the common suffix is used. Either
/// suffix is capped by the stored selection. All returned counts are relative
/// to the stored selection, and all offsets and lengths are UTF-16 code units,
/// matching DOM selections and GPUI's input-handler protocol.
pub(crate) fn diff_input(
    old_value: &str,
    new_value: &str,
    stored_selection: (u32, u32),
    post_edit_caret: Option<u32>,
) -> InputEdit {
    let old_units: Vec<u16> = old_value.encode_utf16().collect();
    let new_units: Vec<u16> = new_value.encode_utf16().collect();
    let old_len = old_units.len();
    let new_len = new_units.len();

    // DOM selection endpoints are authoritative edit bounds, but clamp them
    // so stale or malformed state can never index out of range.
    let selection_start = (stored_selection.0 as usize).min(old_len);
    let selection_end = (stored_selection.1 as usize)
        .min(old_len)
        .max(selection_start);
    let max_prefix = selection_start;
    let max_suffix = old_len - selection_end;

    let anchored_suffix = post_edit_caret
        .map(|caret| new_len.saturating_sub(caret as usize))
        .filter(|&suffix_length| {
            suffix_length <= old_len
                && old_units[old_len - suffix_length..] == new_units[new_len - suffix_length..]
        });
    let common_suffix = old_units
        .iter()
        .rev()
        .zip(new_units.iter().rev())
        .take_while(|(old_unit, new_unit)| old_unit == new_unit)
        .count();
    let mut suffix_length = anchored_suffix.unwrap_or(common_suffix).min(max_suffix);

    // A valid Rust string encodes to UTF-16 as whole surrogate pairs. Moving
    // a boundary that falls inside a pair outward keeps `inserted_text`
    // lossless and avoids handing GPUI half of a character.
    while suffix_length > 0 && splits_surrogate_pair_tail(&new_units, suffix_length) {
        suffix_length -= 1;
    }

    let mut prefix_length = old_units
        .iter()
        .zip(&new_units)
        .take_while(|(old_unit, new_unit)| old_unit == new_unit)
        .count()
        .min(max_prefix)
        .min(old_len - suffix_length)
        .min(new_len - suffix_length);
    while prefix_length > 0 && splits_surrogate_pair(&old_units, prefix_length) {
        prefix_length -= 1;
    }

    let replaced_old_end = old_len - suffix_length;
    let removed_before_selection = selection_start.saturating_sub(prefix_length);
    let removed_after_selection = replaced_old_end.saturating_sub(selection_end);
    let inserted_text =
        String::from_utf16_lossy(&new_units[prefix_length..new_len - suffix_length]);

    InputEdit {
        removed_before_selection,
        removed_after_selection,
        inserted_text,
    }
}

fn splits_surrogate_pair(units: &[u16], boundary: usize) -> bool {
    boundary > 0
        && boundary < units.len()
        && is_high_surrogate(units[boundary - 1])
        && is_low_surrogate(units[boundary])
}

fn splits_surrogate_pair_tail(units: &[u16], suffix_length: usize) -> bool {
    suffix_length > 0
        && suffix_length < units.len()
        && is_high_surrogate(units[units.len() - suffix_length - 1])
        && is_low_surrogate(units[units.len() - suffix_length])
}

fn is_high_surrogate(unit: u16) -> bool {
    (0xD800..=0xDBFF).contains(&unit)
}

fn is_low_surrogate(unit: u16) -> bool {
    (0xDC00..=0xDFFF).contains(&unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD_JSON: &str =
        r#"{"path":"edit.txt","content":"ORIGINAL_CONTENT_FROM_STUB_SHOULD_BE_REPLACED"}"#;
    const NEW_JSON: &str =
        r#"{"path":"edit.txt","content":"EDITED_BY_BROWSER_TEXTAREA_2026-12-30 | 编辑后的内容"}"#;

    #[test]
    fn full_json_selection_replacement_keeps_the_shared_prefix() {
        let old_units = OLD_JSON.encode_utf16().count();
        let new_units = NEW_JSON.encode_utf16().count();
        assert_eq!(old_units, 77);
        assert_eq!(new_units, 78);

        let edit = diff_input(
            OLD_JSON,
            NEW_JSON,
            (0, old_units as u32),
            Some(new_units as u32),
        );

        assert_eq!(edit.inserted_text, NEW_JSON);
        assert_eq!(edit.removed_before_selection, 0);
        assert_eq!(edit.removed_after_selection, 0);
    }

    #[test]
    fn partial_selection_replacement_ignores_shared_inserted_prefix() {
        // Selection "cd" (2..4) becomes "cde"; the new value shares a longer
        // prefix with the old one, which used to move the edit boundary.
        let edit = diff_input("abcdef", "abcdeef", (2, 4), Some(5));

        assert_eq!(edit.inserted_text, "cde");
        assert_eq!(edit.removed_before_selection, 0);
        assert_eq!(edit.removed_after_selection, 0);
    }

    #[test]
    fn fallback_suffix_is_capped_at_the_selection_end() {
        // Selection "cd" (2..4) becomes "xcd": the greedy common suffix also
        // contains "cd", which is inside the replacement and must not be kept.
        let edit = diff_input("abcdef", "abxcdef", (2, 4), None);

        assert_eq!(edit.inserted_text, "xcd");
        assert_eq!(edit.removed_before_selection, 0);
        assert_eq!(edit.removed_after_selection, 0);
    }

    #[test]
    fn collapsed_insertion_replaces_only_the_inserted_text() {
        // Caret before "pact"; inserting "pactor " shares "p" with the text
        // that follows and must not reach back into "the ".
        let edit = diff_input("the pact", "the pactor pact", (4, 4), Some(11));

        assert_eq!(edit.inserted_text, "pactor ");
        assert_eq!(edit.removed_before_selection, 0);
        assert_eq!(edit.removed_after_selection, 0);
    }

    #[test]
    fn backspace_removes_units_before_the_caret() {
        let edit = diff_input("a\u{1F600}中b", "a\u{1F600}b", (4, 4), Some(3));

        assert_eq!(edit.inserted_text, "");
        assert_eq!(edit.removed_before_selection, 1);
        assert_eq!(edit.removed_after_selection, 0);
    }

    #[test]
    fn backspace_removes_a_whole_surrogate_pair() {
        // "中" follows the emoji; backspace deletes the emoji (two units).
        let edit = diff_input("a\u{1F600}中b", "a中b", (3, 3), Some(1));

        assert_eq!(edit.inserted_text, "");
        assert_eq!(edit.removed_before_selection, 2);
        assert_eq!(edit.removed_after_selection, 0);
    }

    #[test]
    fn forward_delete_removes_units_after_the_caret() {
        let edit = diff_input("a\u{1F600}中b", "a\u{1F600}b", (3, 3), Some(3));

        assert_eq!(edit.inserted_text, "");
        assert_eq!(edit.removed_before_selection, 0);
        assert_eq!(edit.removed_after_selection, 1);
    }

    #[test]
    fn deleting_the_selection_keeps_the_surrounding_text() {
        let edit = diff_input("abcdef", "abef", (2, 4), Some(2));

        assert_eq!(edit.inserted_text, "");
        assert_eq!(edit.removed_before_selection, 0);
        assert_eq!(edit.removed_after_selection, 0);
    }

    #[test]
    fn replacement_counts_utf16_units_for_emoji_and_chinese() {
        // Selection covers "😀中" (units 1..4); "😁文" is three UTF-16 units
        // and shares the high surrogate with the selected emoji.
        let edit = diff_input("a\u{1F600}中b", "a\u{1F601}文b", (1, 4), Some(4));

        assert_eq!(edit.inserted_text, "\u{1F601}文");
        assert_eq!(edit.removed_before_selection, 0);
        assert_eq!(edit.removed_after_selection, 0);
    }

    #[test]
    fn chinese_partial_selection_keeps_the_shared_prefix() {
        // Replace "世界" with "世界和平": the extra two characters share the
        // selected text's prefix and must be inserted, not treated as kept.
        let edit = diff_input("你好世界", "你好世界和平", (2, 4), Some(6));

        assert_eq!(edit.inserted_text, "世界和平");
        assert_eq!(edit.removed_before_selection, 0);
        assert_eq!(edit.removed_after_selection, 0);
    }

    #[test]
    fn ime_commit_shape_with_cjk_and_emoji() {
        // An IME-style commit replacing "ab" (1..3) with "中文😀" (4 units).
        // Composition events themselves own the commit; this is the diff the
        // post-composition input path recovers for the same replacement.
        let edit = diff_input("xaby", "x中文\u{1F600}y", (1, 3), Some(5));

        assert_eq!(edit.inserted_text, "中文\u{1F600}");
        assert_eq!(edit.removed_before_selection, 0);
        assert_eq!(edit.removed_after_selection, 0);
    }

    #[test]
    fn caret_anchored_suffix_is_preferred_when_it_verifies() {
        // Like an autocorrect/IME rewrite reaching past the stored selection:
        // "xabcY" becomes "abcY", caret after "abc". The anchored suffix is
        // "Y"; greedy suffix matching would also swallow "abc".
        let edit = diff_input("xabcY", "abcY", (1, 1), Some(3));

        assert_eq!(edit.inserted_text, "abc");
        assert_eq!(edit.removed_before_selection, 1);
        assert_eq!(edit.removed_after_selection, 3);
    }

    #[test]
    fn without_a_caret_the_common_suffix_is_used() {
        let edit = diff_input("xabcY", "abcY", (1, 1), None);

        assert_eq!(edit.inserted_text, "");
        assert_eq!(edit.removed_before_selection, 1);
        assert_eq!(edit.removed_after_selection, 0);
    }

    #[test]
    fn suffix_boundary_does_not_split_a_surrogate_pair() {
        // U+1F600 and U+1F200 both end in the low surrogate 0xDE00. A
        // one-unit common suffix would start inside the pair and turn the
        // inserted text into U+FFFD through from_utf16_lossy.
        let old = "a\u{1F600}";
        let new = "a\u{1F200}";
        let edit = diff_input(old, new, (0, 1), None);

        assert_eq!(edit.inserted_text, new);
        assert_eq!(edit.removed_before_selection, 0);
        assert_eq!(edit.removed_after_selection, 2);
        assert!(!edit.inserted_text.contains('\u{FFFD}'));
    }

    #[test]
    fn prefix_boundary_does_not_split_a_surrogate_pair() {
        // Stored caret is after the emoji, but the edit rewrites it (as an
        // autocorrect or IME rewrite reaching left of the selection does).
        // The shared high surrogate must not leave the pair inside the edit.
        let old = "\u{1F600}x";
        let new = "\u{1F601}x";
        let edit = diff_input(old, new, (2, 2), Some(2));

        assert_eq!(edit.inserted_text, "\u{1F601}");
        assert_eq!(edit.removed_before_selection, 2);
        assert_eq!(edit.removed_after_selection, 0);
        assert!(!edit.inserted_text.contains('\u{FFFD}'));
    }
}
