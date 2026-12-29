## Purpose

Let readers navigate a compiled Typst document from the native paged preview window, whether it runs standalone or with an editor.

## ADDED Requirements

### Requirement: Resizable split inside the native viewer

The native preview window SHALL present an outline on the left and a document on the right, separated by a draggable vertical divider. The panes SHALL scroll independently. Resizing, hiding or restoring the outline SHALL preserve the zoom setting and the reader's place as far as the new viewport allows.

#### Scenario: First display

- **WHEN** the first rendered document contains bookmarks
- **THEN** the outline and document appear side by side inside the same preview window

#### Scenario: First display without a usable outline

- **WHEN** the first rendered document has no bookmarks or the server lacks outline support
- **THEN** the document starts at full width with an edge control to reveal the outline status

#### Scenario: Resize while reading

- **WHEN** the reader drags the divider left or right midway through a zoomed document
- **THEN** the outline changes width and the document fits the remaining pane while the same passage stays visible
- **AND** the resize sends no navigation request and does not reconnect the preview

#### Scenario: Hide and restore

- **WHEN** the reader uses the divider's chevron or drags it to the left edge and releases
- **THEN** the document occupies the full width and the hidden list leaves the keyboard focus order
- **AND** the edge control restores the previous expanded width within the current window bounds, or the reader can drag the edge out to select a different width
- **AND** document updates and reconnects preserve the chosen layout within this window

#### Scenario: Keyboard access to the split

- **WHEN** the separator has keyboard focus
- **THEN** Left and Right adjust the width and Enter hides or restores the outline
- **AND** the separator remains reachable in either state

#### Scenario: Browse without tracking

- **WHEN** the reader scrolls the sidebar or moves keyboard focus among rows
- **THEN** the page stays put until activation
- **AND** scrolling the document leaves the list alone, with no current-section indicator or persistent selection

### Requirement: Compiled bookmark hierarchy

The viewer SHALL display every item in Tinymist's compiled bookmark tree in document order, with nested items indented and all branches expanded. Separate occurrences SHALL remain individually navigable even when titles are identical.

#### Scenario: Nested, generated and filtered headings

- **WHEN** a document combines includes, generated headings, explicit bookmark overrides and skipped ancestors
- **THEN** the sidebar shows the same titles, ordering and parentage as the compiled bookmark tree
- **AND** two headings named “Definition” activate their own destinations

#### Scenario: Successful compile with no bookmarks

- **WHEN** the last bookmark is removed and compilation succeeds
- **THEN** the outline reports an empty state when visible and no previous row remains actionable

### Requirement: Local navigation

Activating a valid row SHALL reveal the heading in this viewer at the current zoom. Plain activation SHALL work without an editor and SHALL leave the source and other viewers undisturbed.

#### Scenario: Jump to a heading on a differently sized page

- **WHEN** the reader clicks or presses Enter on a row after zooming or resizing the preview
- **THEN** the destination is visible near the top of the document pane, subject to the document bounds
- **AND** the sidebar stays open and no source or remote viewport request is sent

#### Scenario: Manual scrolling after a jump

- **WHEN** the reader scrolls away from a target and the viewer redraws or recompiles
- **THEN** the previous activation is not replayed

#### Scenario: The editor requests a preview jump

- **WHEN** a connected editor asks to reveal the source cursor in the preview
- **THEN** the viewer scrolls once to a valid occurrence on the closest page, even with the outline hidden
- **AND** the viewer sends no source request back and leaves the outline alone

#### Scenario: Missing or invalid destination

- **WHEN** a row has no usable page position
- **THEN** the viewer disables navigation for that row and keeps valid descendants usable

### Requirement: Optional source navigation

Ctrl-click or Ctrl-Enter (Command on macOS) SHALL perform the same local jump and request source navigation once through Tinymist's existing host integration. A unique resolvable heading span SHALL take priority. For absent, ambiguous or unresolvable heading spans the resolver SHALL use the first source-backed rendered text strictly after the heading and before the next heading of any level or the end of the document.

#### Scenario: A heading in an included file

- **WHEN** a reader Ctrl-clicks a heading with a unique source in an included file, with two viewers connected and a host listening
- **THEN** the initiating preview scrolls and the host receives one request for that heading in the included file

#### Scenario: A generated heading shares a template span

- **WHEN** the heading's source is shared and the first following source-backed text occurs after a page break
- **THEN** the host receives the start of that text
- **AND** earlier text, the heading's own glyphs and running page headers or footers are excluded

#### Scenario: Empty section or end of document

- **WHEN** a heading without a distinct source is followed by another heading, even an unbookmarked subheading, or reaches document end before any usable text
- **THEN** the preview navigates and the source stays put
- **AND** the resolver never searches backward, enters the next section or guesses a file end

#### Scenario: No editor attached

- **WHEN** a reader performs a modified activation without an attached host
- **THEN** the preview still navigates and remains usable without launching an editor

### Requirement: Outline and page consistency

Each actionable outline SHALL correspond to the displayed successful compilation. Unsupported or malformed outline data SHALL leave ordinary page viewing available. Connections without outline support SHALL keep their existing page protocol.

#### Scenario: Edits, compile errors and stale activations

- **WHEN** a compile fails and the viewer retains the last good pages
- **THEN** it retains their matching outline
- **AND** after a successful replacement, clicks queued against the old tree cannot target the new pages or source

#### Scenario: Reconnect and mixed versions

- **WHEN** a viewer reconnects, including to a server without outline support
- **THEN** it discards old navigation targets and requests the current pages normally
- **AND** with no valid outline it reports unavailability separately from an empty tree

#### Scenario: Reopen a browsing preview from the editor

- **WHEN** the editor requests the same primary browsing preview with automatic opening after its window was closed
- **THEN** Tinymist opens the running task's bound address and retains unsaved edits
- **AND** it does not take over a dedicated preview or background task

#### Scenario: A client that has not requested an outline

- **WHEN** an older viewer or existing browser frontend connects alongside a sidebar-capable viewer
- **THEN** it receives no additional outline frames and continues to render normally
