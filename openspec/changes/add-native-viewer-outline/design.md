# Outline for the native preview

[Try the interactive mockup](mockup.html) with sample pages.

## Reading and navigation

When the document has bookmarks, the native viewer shows them on the left and the pages on the right. The outline includes headings from other files and generated content. All branches are expanded. The list stays put as you scroll the document.

| Action | Result |
| --- | --- |
| Drag the divider | Resize the outline while keeping the same passage in view. |
| Drag to the left edge or click the chevron | Hide the outline. The edge chevron restores its previous width. |
| Click a heading or press Enter | Scroll this preview to the heading at the current zoom. |
| Hold Ctrl, or Command on macOS, while activating a heading | Also ask the attached editor to reveal the source. |

If a heading has no unique source, Tinymist looks for the first text after it that maps to a source file. The search stops at the next heading, even a hidden one, or at document end. If there is no match, only the preview moves.

## What changes

The viewer handles the split and scrolling. Tinymist already builds the bookmark tree for editors. The preview server needs to share it with the viewer and resolve optional source jumps. Reading works without an editor. Older servers still show pages.

## Further reading

[Viewer layout](viewer.md) · [Protocol and compatibility](protocol.md) · [Source navigation](source-navigation.md) · [Behavior scenarios](specs/native-viewer-outline/spec.md) · [Implementation plan](tasks.md)
