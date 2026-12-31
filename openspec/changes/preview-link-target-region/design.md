# Design

## Context

The preview already parses one-based page coordinates from SVG links and resolves HTML fragments. The renderer retains page data even when partial rendering or slide mode omits the destination from the visible SVG.

## Goals / Non-Goals

Keep navigation, reading position and the wire protocol stable. The window is a temporary reading aid. External page fetching and interactive nested previews are out of scope.

## Decisions

- Use the current render session to paint a window in page coordinates. This avoids depending on cloned SVG nodes, shared glyph IDs or the current zoom level.
- A link supplies a point without element dimensions. Measure the painted rows around that point, use gaps between blocks to trim the crop, then scale down to fit the available space. Keep a bounded context window when the edges are unclear.
- For HTML, build an inert excerpt from the local target. Limit the copied content and avoid replaying scripts or activating links.
- Share delayed display and dismissal across links. Only managed links participate. Retain the existing description for accessibility and fallback. Discard obsolete results when the active link or document changes.

## Risks / Trade-offs

- The canvas renderer draws at page-relative offsets. Cap the backing store and clip to the target rectangle so large pages have bounded cost.
- HTML excerpts can reflow in a narrow viewer. Favor readable content over reproducing the entire page layout.
- Whitespace can occur inside figures or between columns. The crop is an estimate, and the reader can still follow the link for the full page.
