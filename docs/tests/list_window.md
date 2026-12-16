# src/tui/list_window.rs — the shared list visible-window helper

Test files: `src/tui/list_window.rs` (in-crate)
Issue: #263 (slash-menu + picker scroll/wrap; the helper is the 1:1 port
of the upstream `SelectList.getVisibleRange`, `select-list.ts:181-190`;
also covered by the issue matrix
[263-slashmenu-scroll.md](263-slashmenu-scroll.md))

| ID   | Scenario                             | Input / setup                          | Expected result                                                              | Test name                                          |
| ---- | ------------------------------------ | -------------------------------------- | ---------------------------------------------------------------------------- | -------------------------------------------------- |
| T-01 | Centred window mid-list              | `visible_range(13, 26, 8)`             | `(9, 17)` — start = sel − floor(max_visible/2); sel inside the window       | `window_is_centred_mid_list`                       |
| T-02 | Clamp at the list start              | `visible_range(0, 26, 8)`; `(3, 26, 8)` | both `(0, 8)` — the window pins at 0                                        | `window_pins_at_the_list_start`                    |
| T-03 | Clamp at the list end                | `visible_range(25, 26, 8)`; `(20, 26, 8)` | `(18, 26)` (start clamps to len − max_visible); `(16, 24)` — sel visible | `window_pins_at_the_list_end`                      |
| T-04 | `len < max_visible`                  | `visible_range(0, 3, 8)`; `(2, 3, 8)`  | both `(0, 3)` — the list renders whole                                      | `list_shorter_than_the_window_renders_whole`       |
| T-05 | `len == 0`                           | `visible_range(0, 0, 8)`; `(5, 0, 8)`  | `(0, 0)` — an empty window, no underflow/panic                              | `empty_list_has_an_empty_window`                   |