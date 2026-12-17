# Issue #263 — slash-menu + picker scroll/wrap fix

Test files: `src/tui/list_window.rs` (in-crate — the shared `visible_range`
unit tests; matrix [list_window.md](list_window.md)), `src/tui/mod.rs`
(in-crate — the `tui::tests::wp263_*` slash-menu rows), `src/tui/picker.rs`
(in-crate — the extended `navigation_wraps_and_pages` rendered-row
assertions), `tests/tui.rs` (the PTY acceptance test)
Issue: #263 (slash menu: no scrolling past entry 8, ineffective wrap,
Enter completing an invisible selection; branch `fix/tui-slash-menu-scroll`)

Upstream reference: `upstream/packages/tui/src/components/select-list.ts`
(`getVisibleRange` :181-190 — centred + clamped window; page keys via
`keybindings.ts` `getSelectPageIndex` :327-339 — clamped one-page jump),
pin `64a15f4`. Window height stays **8** (pi-rust's intentional choice;
upstream's `autocompleteMaxVisible` default 5 is NOT adopted).

| ID   | Scenario                                                                              | Input / setup                                                                                                             | Expected result                                                                                                                                                     | Test name                                                        |
| ---- | ------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------- |
| T-01 | `visible_range` centres the window mid-list                                           | `visible_range(13, 26, 8)`                                                                                                | `(9, 17)` — start = sel − floor(max/2); the selection sits inside the window                                                                                       | `list_window::tests::window_is_centred_mid_list`                |
| T-02 | `visible_range` clamps at the list start                                              | `visible_range(0, 26, 8)` and `visible_range(3, 26, 8)`                                                                   | both `(0, 8)` — the window pins at index 0                                                                                                                        | `list_window::tests::window_pins_at_the_list_start`             |
| T-03 | `visible_range` clamps at the list end                                                | `visible_range(25, 26, 8)` and `visible_range(20, 26, 8)`                                                                 | `(18, 26)` (start clamps to len − max_visible) and `(16, 24)` — the selection stays visible                                                                       | `list_window::tests::window_pins_at_the_list_end`               |
| T-04 | List shorter than the window                                                          | `visible_range(0, 3, 8)`, `visible_range(2, 3, 8)`                                                                        | both `(0, 3)` — the whole list renders                                                                                                                             | `list_window::tests::list_shorter_than_the_window_renders_whole` |
| T-05 | Empty list                                                                            | `visible_range(0, 0, 8)`, `visible_range(5, 0, 8)`                                                                        | `(0, 0)` — an empty window, no panic                                                                                                                               | `list_window::tests::empty_list_has_an_empty_window`            |
| T-06 | The slash menu window follows Down past row 8 (+ the Enter hazard)                    | `/` opens the 26-entry menu; 8×Down (NB: the issue text says "9×Down → index 8", but from sel=0 nine Downs land on index 9 — the code is the reference); then Enter | sel = 8; `/bug` rendered, `/settings` scrolled out; the selection row carries the accent fg, the `/copy` neighbour stays muted; Enter completes `/bug ` (the visible selection — Enter can no longer complete an invisible one) | `tui::tests::wp263_slash_menu_window_follows_selection` |
| T-07 | Up from entry 1 wraps **visibly** to the last entry                                   | `/` then Up on sel=0                                                                                                      | sel = 25 (`mcp`); the last entry is rendered + highlighted (accent fg), `/settings` scrolled out (before the fix the highlight vanished instead of wrapping)       | `tui::tests::wp263_slash_menu_up_wraps_visibly`                 |
| T-08 | pageUp/pageDown jump one page, clamped — no wrap                                      | `/` then PageDown ×4, PageUp ×4                                                                                          | 8 → 16 → 24 → 25 (clamp at the end), then 17 → 9 → 1 → 0 (clamp at the start); page size = the visible rows (8); the window followed back to the list start         | `tui::tests::wp263_slash_menu_page_keys_jump_and_clamp`         |
| T-09 | The Picker's rendered window follows the selection (wrap + pages)                     | 12 items; Up (wrap to 11), Down (to 0), PageDown ×2 (to 11, clamped), PageUp (to 3) — rendered-row assertions added to the existing index assertions | the wrapped/clamped/page-jumped selection is always among the rendered rows (`▸ n/…`), the off-window rows are not (e.g. sel=11 → rows 4–11, no `item-00`)         | `picker::tests::navigation_wraps_and_pages` (extended)          |
| T-10 | PTY acceptance: scroll + highlight + visible wrap under a real terminal               | PTY harness (Linux-only guard, the `tests/tui_advanced.rs` pattern); `/` → wait for the menu → 9×Down → back to entry 1 → Up; the harness decodes the per-cell SGR foreground off the stream so the accent role is assertable | after 9×Down the entry at the new selection (`/copy`, index 9) is visible + highlighted (accent `167,152,215`), `/settings` gone, the `/bug` neighbour not highlighted; after Up from entry 1 the LAST entry (`/mcp`) is visible + highlighted; ctrl+d exits 0 | `tui_slash_menu_scroll` (tests/tui.rs) |

Notes:

- The PTY acceptance test is **Linux-only** (repo rule — the PTY scenarios
  hang on the macOS runners; Windows/macOS run the headless suite only).
- The harness asserts the highlight via the decoded **foreground color**
  (the menu rows are single-styled spans: selection = the theme accent,
  the rest muted) — the character grid alone cannot show the highlight.
- The `(n/total)` position indicator and the best-match preselect on
  prefix filter are documented parity gaps **not** fixed here — epic E8
  (`docs/epics.md` — M19), E8S1/E8S2.