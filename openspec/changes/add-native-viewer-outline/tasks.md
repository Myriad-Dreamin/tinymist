## 1. Share the bookmark model

- [x] 1.1 In `typst-preview`, share the compiled bookmark extraction and title conversion with the native snapshot. Compare both trees on includes, generated headings, duplicates, bookmark overrides, skipped parents and an empty document. Preserve existing editor JSON.
- [x] 1.2 Define the versioned snapshot and row reference in the shared preview protocol. Round-trip nested data, reject invalid positions safely and verify that no paths or editor span IDs are serialized.

## 2. Transport one matching snapshot

- [x] 2.1 Implement the [per-connection opt-in](protocol.md) for CLI and language-server previews. Test that missing or unknown versions preserve the current page protocol and existing origin checks.
- [x] 2.2 Pair the tree and page bytes from the same compile view in the renderer and connection writer. Test first load, refresh, coalesced edits, compilation failure, replacement by an empty tree and a second client without the capability.
- [x] 2.3 Stage the outline in the native client and publish it alongside successfully rendered pages. Exercise malformed metadata, render failure, reconnect and an older page-only server. Verify obsolete targets cannot be activated.

## 3. Navigate within the native viewer

- [x] 3.1 Build the [two-pane layout](viewer.md). Test initial display with bookmarks, an empty tree and an older server. Verify independent scrolling, indented rows, long titles and focus movement.
- [x] 3.2 Add the accessible vertical divider and edge chevron. Test dragging, hiding, restoring the previous width, keyboard resizing, window constraints and focus when hidden. Verify the preview stays mounted and recompilation preserves the split.
- [x] 3.3 Share page geometry with the zoom portal and apply each jump once after layout. Test mixed page sizes, gaps, zoom, horizontal panning, document edges and reading-position preservation while resizing, hiding and restoring the left pane.
- [x] 3.4 Bind plain click and Enter to local activation. Verify duplicate titles jump to distinct destinations, a repeated click works, a later redraw does not repeat the jump and a second viewer stays put.
- [x] 3.5 Preserve explicit editor-to-preview navigation. Exercise multiple occurrences, malformed positions and navigation with the outline hidden. Check both directions with an attached editor.

## 4. Add optional source navigation

- [x] 4.1 Resolve unique heading spans on the server. For ambiguous or missing spans, test the bounded forward search with the [generated-heading fixture](source-navigation.md#generated-heading-fixture), grouped frames, columns, page artifacts and an included file. Verify hidden headings and document end both stop the scan.
- [x] 4.2 Handle the versioned source request once per activation and route the result through the existing host channel. Test stale revisions, out-of-range rows, a disconnected host, two simultaneous viewers and a second activation on the same connection.
- [x] 4.3 Bind Ctrl-click and Ctrl-Enter (Command on macOS), update viewer help and verify that unavailable source navigation leaves local scrolling functional.

## 5. Verify the integrated behavior

- [x] 5.1 Run `cargo fmt --check --all`, `cargo test -p tinymist-preview -p tinymist-viewer` and preview-specific tests in `tinymist` and `tinymist-cli` with the preview feature enabled. Check that normal page clicks, zoom, copying, links, help and title-bar controls still work.
- [x] 5.2 Smoke-test matching binaries in an isolated desktop with a standalone preview, then with a recording host. Compare against an older server and a browser client. Confirm one source event per successful modified activation and zero for plain clicks, empty sections and EOF.
- [x] 5.3 Document divider gestures, keyboard controls, modifiers and mixed-version behavior in the relevant Typst source under `docs/tinymist`. Check the rendered instructions against the running viewer.
- [x] 5.4 Close a browsing viewer and reopen it from the editor. Verify that it uses the same server and includes unsaved edits.
