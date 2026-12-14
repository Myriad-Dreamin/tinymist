## Why

Readers of long Typst documents need to jump between sections without losing their place in the source. Tinymist already computes a bookmark tree, but the native GPU viewer has no way to display it.

## What Changes

- Split the native preview window into an outline on the left and the document on the right. Drag the vertical divider to resize the panes or hide the outline. A small control on the edge restores its previous width.
- Display the compiled bookmark hierarchy in reading order, including headings from included files and generated content. Respect Typst's bookmark settings.
- Activate a heading to scroll this viewer. A modified activation also asks Tinymist to reveal its source through the existing host integration. Reading and navigating work with no editor attached.
- Honor a connected editor's explicit request to scroll the preview to the cursor, using the same page positioning as an outline jump.
- Reopen the same running browsing preview when the editor requests it again after the window closes.
- Deliver bookmarks with the matching rendered document on the existing preview connection. Preserve ordinary page rendering with older peers and leave other clients' viewports alone.

## Capabilities

### New Capabilities

- `native-viewer-outline` covers the native sidebar, preview navigation, optional source navigation and compatible delivery of the compiled bookmark tree.

### Modified Capabilities

None. Preview provider selection, launch arguments and workspace trust rules stay unchanged.

## Impact

- `tinymist-viewer` owns the split, tree, focus and page positioning. The native UI uses the viewer's existing Rust toolkit.
- The preview server must [send the compiled tree](protocol.md) over the viewer's existing WebSocket and [resolve modified clicks](source-navigation.md) through the host integration.
- Existing editor integrations, browser frontends and GPU rendering stay unchanged. The proposal needs no new listener or application dependency.
