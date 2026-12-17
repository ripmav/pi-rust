//! WP-263 (#263): the list visible-window helper shared by the `/` slash
//! menu and the [`crate::tui::picker::Picker`] — a 1:1 port of the
//! upstream `SelectList` viewport math (`upstream/packages/tui/src/
//! components/select-list.ts` `getVisibleRange`): the window is centred
//! on the selection and clamped at both list ends, so the selection is
//! always inside the rendered window (Enter can never complete an
//! invisible selection).

/// The visible window `(start, end)` (half-open, item indices) of a
/// `len`-item list shown `max_visible` rows at a time, centred on `sel`
/// and clamped to the list bounds:
///
/// ```text
/// start = max(0, min(sel - floor(max_visible / 2), len - max_visible))
/// end   = min(start + max_visible, len)
/// ```
///
/// A list shorter than the window renders whole (`(0, len)`); an empty
/// list yields `(0, 0)`.
pub fn visible_range(sel: usize, len: usize, max_visible: usize) -> (usize, usize) {
    if len == 0 {
        return (0, 0);
    }
    let start = sel
        .saturating_sub(max_visible / 2)
        .min(len.saturating_sub(max_visible));
    let end = (start + max_visible).min(len);
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_is_centred_mid_list() {
        // 26 items, 8 rows, sel=13: start = 13 - floor(8/2) = 9.
        assert_eq!(visible_range(13, 26, 8), (9, 17));
        // The selection sits inside the window (the hazard contract).
        let (start, end) = visible_range(13, 26, 8);
        assert!(start <= 13 && 13 < end, "sel visible: {start}..{end}");
    }

    #[test]
    fn window_pins_at_the_list_start() {
        // sel below the centring offset: the window pins at 0.
        assert_eq!(visible_range(0, 26, 8), (0, 8));
        assert_eq!(visible_range(3, 26, 8), (0, 8));
    }

    #[test]
    fn window_pins_at_the_list_end() {
        // sel=25 (the last of 26): start clamps to len - max_visible = 18.
        assert_eq!(visible_range(25, 26, 8), (18, 26));
        // One above the clamp point: still clamped-ish, sel visible.
        assert_eq!(visible_range(20, 26, 8), (16, 24));
    }

    #[test]
    fn list_shorter_than_the_window_renders_whole() {
        assert_eq!(visible_range(0, 3, 8), (0, 3));
        assert_eq!(visible_range(2, 3, 8), (0, 3));
    }

    #[test]
    fn empty_list_has_an_empty_window() {
        assert_eq!(visible_range(0, 0, 8), (0, 0));
        assert_eq!(visible_range(5, 0, 8), (0, 0));
    }
}
