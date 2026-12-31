# Link destination previews

## Purpose

Readers can inspect a cross-reference in the built-in preview while keeping their place.

## ADDED Requirements

### Requirement: Internal links show their destination in context

The built-in preview SHALL show a bounded window near an internal link on sustained hover or keyboard focus when the target can be rendered. The window SHALL fit the viewer and leave the reading position and link activation unchanged.

#### Scenario: Reference to another page

- **WHEN** a reader hovers over a reference to an offscreen destination
- **THEN** the window shows the page number and the rendered region containing the target and nearby content
- **AND** the current page and scroll position stay unchanged

#### Scenario: HTML fragment

- **WHEN** a reader focuses a link to a figure or section in HTML preview
- **THEN** the window shows a non-interactive excerpt of the referenced content

#### Scenario: Destinations of different sizes

- **WHEN** a reader previews a short note and then a larger figure
- **THEN** the window SHALL shrink to the note and expand for the figure within the available viewport
- **AND** the visible region scales down to fit a narrow viewer

### Requirement: Hover windows follow the current link and document

The preview SHALL dismiss transient windows and discard pending results when the reader leaves the link, presses Escape, scrolls, or the document changes.

#### Scenario: Document changes during rendering

- **WHEN** the destination changes before a window finishes rendering
- **THEN** the old region never appears and a new hover uses the updated destination

### Requirement: Link descriptions remain available

The preview SHALL preserve author-supplied titles and external address tooltips and provide a text fallback when a region is unavailable.

#### Scenario: External or titled link

- **WHEN** a reader hovers over an external link or one with an author-supplied title
- **THEN** the existing tooltip remains available without a second window or a request to the destination

#### Scenario: Unavailable region

- **WHEN** the target cannot be rendered
- **THEN** the link still offers its available destination text and works normally
