# Native viewer layout and navigation

[Design](design.md) · [Interactive mockup](mockup.html) · [Behavior scenarios](specs/native-viewer-outline/spec.md)

The [native viewer](../../../crates/tinymist-viewer/src/main.rs) uses Xilem, Masonry and Vello. [Preview NG](../../../tools/typst-preview-frontend-ng/src/outline.ts) builds DOM buttons. Both can use Tinymist's [bookmark extraction](../../../crates/typst-preview/src/outline.rs), with separate widgets for each UI.

The proof of concept covers paged documents. It leaves out section tracking, selection history, folding, search, persistent settings, HTML and slide-specific navigation. Existing editors, launch options and GPU rendering stay unchanged.

## Layout

**Expanded**

```text
┌                       Geometry.typ                    [?] [–] [□] [×] ┐
│ Outline           [‹]                                                 │
│ Introduction       │                                                  │
│ Geometry           │     Definition                                   │
│   Definition       ┊                                                  │
│   Examples         │     Let X be a smooth projective variety …       │
│ Applications       │                                                  │
│   Definition       │                                                  │
└────────────────────┴──────────────────────────────────────────────────┘
```

**Hidden**

```text
┌                       Geometry.typ                    [?] [–] [□] [×] ┐
│[›]                                                                    │
│                                                                       │
│       Definition                                                      │
│                                                                       │
│       Let X be a smooth projective variety …                          │
└───────────────────────────────────────────────────────────────────────┘
```

Keep the existing title bar. Lay out the panes along `Axis::Horizontal` so the separator is vertical. Keep the right pane, [zoom portal](../../../crates/tinymist-viewer/src/zoom_portal.rs), status and help overlays, and connection task mounted throughout. Observe the width of the right pane for page fitting.

On first load, show the outline if the document has bookmarks. Otherwise leave the edge control available to reveal the empty or unsupported state. Subsequent compiles and reconnects respect the user's choice.

| Gesture | Behavior |
| --- | --- |
| Drag the divider | Use a thin rule with a wider hit area and a horizontal resize cursor. Start near 240 logical pixels. Allow a minimum of 160 where space permits and reserve at least 60% for the preview. |
| Drag toward the left edge | Preview collapse below half the minimum width. Release to commit, retaining the width from before the gesture. |
| Click the chevron | Hide the outline or restore its previous width. Leave just the chevron at the left edge when hidden. |
| Drag the edge outward | Reopen at the chosen width. |
| Resize the window | Clamp the actual width without overwriting the preferred width. |

The stock splitter clamps its width internally. Track the pointer gesture explicitly so reaching the minimum width and intentionally hiding the pane are distinct actions.

## Focus and state

- Give the separator a name, current width and keyboard focus. Left and Right resize it. Enter hides or restores the pane. Remove hidden rows from the focus order.
- Traverse the immutable tree in preorder. Indent children, wrap long titles and supply a fallback for an empty title. Show hover and keyboard focus without storing a current section. Up and Down move focus. Enter activates a row. Describe the source modifier in viewer help.
- Keep the preferred width and visibility in the window. Keep focus and scrolling in the tree widget. Future folding or selection can use a separate model with its own identity across edits.
- An activation carries the connection, [snapshot revision and row index](protocol.md), and intent. A preorder index distinguishes repeated titles within a snapshot. Discard activations after a snapshot or connection change.

## Positioning the preview

Plain activation is local. The existing `outline-sync` message broadcasts a position to other viewers.

The editor can explicitly send a source-to-preview jump. Read the existing `jump,` frame independently of the outline. With several rendered occurrences, follow the browser's rule of using the closest page and choosing the last occurrence for ties. Drop invalid positions and apply the jump once without requesting a source change.

Resolve the one-based page and Typst point coordinates against the same page rectangles used for layout. Account for page gaps, centering, each page's fit scale, user zoom and the portal's child origin. Place the heading just below the top edge. Pan horizontally only if necessary and clamp to document bounds. Disable rows with missing pages or invalid coordinates while leaving their valid children accessible.

Pass a one-shot target to `ZoomPortal` after layout. A repeat click creates a fresh action. Redrawing alone must never replay a jump. Capture a page-relative anchor once per resize, hide or restore gesture and reuse it to avoid accumulating rounding errors.

Measure large outlines before adding row virtualization. Scrolling requires no section lookup.
