# Preview connection and compatibility

[Design](design.md) · [Viewer](viewer.md) · [Source navigation](source-navigation.md)

## Why the preview server changes

Tinymist already computes the compiled bookmark tree. [`OutlineRenderActor`](../../../crates/typst-preview/src/actor/render.rs) sends it to the [editor channel](../../../crates/typst-preview/src/actor/editor.rs). The [native client](../../../crates/tinymist-viewer/src/protocol.rs) receives vector pages and updates on the data WebSocket. Those pages lack the hierarchy, bookmark overrides and source identity needed by the sidebar.

In standalone mode the [CLI](../../../crates/tinymist-cli/src/cmd/preview.rs) accepts one control connection. A viewer could occupy it for a dedicated demo. In [language-server mode](../../../crates/tinymist/src/tool/preview.rs) the editor receives `tinymist/documentOutline` instead. Sending the tree over the existing data connection supports both launch modes and leaves the controller available.

## Why use a header?

The viewer sends `X-Tinymist-Outline: 1` once during the WebSocket upgrade. Each connection opts in independently. Mixed versions still show pages.

| Option | Consequence |
| --- | --- |
| Optional upgrade header | An older server ignores it. A new server sends outline data only to requesting clients. |
| New subscription command after connecting | The current [WebSocket handler](../../../crates/typst-preview/src/actor/webview.rs) treats unknown text as an error and closes the connection. |
| Send the tree to every client | Avoids negotiation but adds traffic and new messages for every browser and legacy viewer. |
| URL parameter | Also works as an opt-in. It changes the connection URL and still requires the server to carry the option from the upgrade to the renderer. |

In a local check against v0.15.14, two successive `current` requests returned two `new,` frames both with and without the header. An experimental `outline-subscribe-v1` text command triggered an unknown-message error and a disconnect. This checks legacy behavior only.

## Exchange

1. Keep the URL, existing origin checks and initial `current` request. Pass the option from the [HTTP upgrade](../../../crates/tinymist/src/tool/preview/http.rs) through `bind_streams` to the paged renderer for this connection. Default to page-only delivery for missing or unknown versions. The header grants no additional access.
2. Produce bookmarks and vector pages from the same successful compilation. Reuse [`get_outline`](../../../crates/typst-preview/src/outline.rs), plain-text titles and bookmark rules. Preserve missing positions for native rows before the existing conversion substitutes `PagedPosition::ORIGIN`. Leave editor output unchanged.
3. Queue the tree and page bytes as one unit. Send a binary frame consisting of the `outline-v1,` prefix and UTF-8 JSON immediately before the matching unchanged `new,` or `diff-v1,` frame. An independent outline broadcast risks matching a newer tree to older pages.

```text
outline-v1,{"revision":7,"items":[{"title":"Geometry","position":{"page_no":2,"x":72,"y":90},"children":[]}]}
```

The viewer uses the tree for local navigation. Only a modified activation sends a [source request](source-navigation.md). The server retains the latest mapping from row indices to heading locations and spans for each participating connection. No source paths or editor span IDs travel with the outline.

The editor has one outline sender per preview task, shared by all data connections. The CLI tracks whether a controller is attached so earlier clicks cannot be delivered to an editor that connects later.

## Refresh and recovery

- Send a complete tree on each new successful compile view and every full refresh. An empty `items` array clears the tree. A delta for the same view may omit it.
- Stage the tree until the matching page frame renders successfully. Publish both together. Keep the last good pair on compile failure. If rendering fails, discard the failed pair and request one full refresh. If that fails, disable navigation until a valid pair arrives.
- Malformed metadata leaves page viewing available. Clear pending metadata and targets on reconnect. Distinguish loading, empty and unavailable states. Never send a source command without a valid snapshot on the current connection.
- If a proxy strips the header or either binary is rolled back, ordinary preview still works. No extra listener, editor configuration or browser changes are required.
