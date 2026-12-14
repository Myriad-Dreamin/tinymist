# Resolving a modified click

[Design](design.md) · [Preview protocol](protocol.md) · [Behavior scenarios](specs/native-viewer-outline/spec.md)

Jump locally first. Given row zero in revision seven, a modified activation also sends `outline-source-v1 7 0` on the same connection. Validate the revision and row against the latest published snapshot and check that the compile view is still current. Ignore malformed, stale or out-of-range requests without closing the connection.

## Choosing the source

1. Use a unique, resolvable heading span. If the element is detached, try the body span as in the existing outline code. Check for shared spans across all compiled headings before filtering bookmarks.
2. For a missing, shared or unresolvable span, traverse paged frames in order, descending into groups. Start strictly after the matching heading's `Tag::End`. Use the first non-whitespace glyph with a resolvable source span and offset. Skip page artifacts such as headers, footers and numbering. Continue across page breaks.
3. Stop at the next heading's `Tag::Start` at any depth, including an unbookmarked heading, or at document end. If boundaries are uncertain or no candidate exists, leave the source alone.

Resolve on demand through the [compile view](../../../crates/tinymist/src/tool/preview/compile.rs). Send one resolved `DocToSrcJump` through the existing host integration. Leave focus to the host. Discard a standalone source action when no controller is attached so it cannot fire later.

One traversal is enough for a fallback click. Frame order can differ from visual order for floats and overlays. Test columns, grouped content and page artifacts before optimizing or introducing an index.

## Why resolve once per connection?

Two local checks against v0.15.14 exposed problems with reusing existing commands directly.

- Sending `srclocation` terminated the standalone server. The [`DocToSrcJumpResolve` mailbox branch](../../../crates/typst-preview/src/actor/editor.rs) returns `false` and exits the editor loop.
- Sending `src-point` once with two viewers connected produced two host events. The [request is broadcast](../../../crates/typst-preview/src/actor/webview.rs). A coordinate hit test also cannot enforce the next-heading boundary.

The outline request bypasses both paths and leaves normal page clicks unchanged.

## Generated-heading fixture

This document produced three distinct bookmarks with the same source span in v0.15.14. Their Typst locations distinguish the three occurrences.

```typst
#set page(header: [Running head], footer: [Running foot])
= Start
#let section(t) = heading(level: 2, t)
#section[Generated A]
#pagebreak()
Following paragraph.
#section[Generated B]
#heading(level: 3, bookmarked: false)[Hidden boundary]
Text that belongs to the hidden subsection.
#section[Generated C]
```

| Modified click | Preview destination | Expected source action |
| --- | --- | --- |
| Start | Start on page 1 | Reveal the literal heading |
| Generated A | A on page 1 | Reveal the start of “Following paragraph.” on page 2 |
| Generated B | B on page 2 | None. The hidden subheading ends the search |
| Generated C | C on page 2 | None. The document ends |
