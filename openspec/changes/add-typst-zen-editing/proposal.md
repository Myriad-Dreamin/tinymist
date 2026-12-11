## Why

Texpst is based on Tinymist and already owns the Typst language service, source editor integration, and live preview. Texpile demonstrates a more focused Typst authoring experience. Texpst should adopt the useful interaction model without importing Texpile's AGPL-3.0 implementation into this Apache-2.0 codebase.

The first deliverable should establish a safe, incremental entry point: a Typst-scoped Zen Editing command that uses the host editor's native focus layout while preserving the existing source document and Tinymist runtime.

## What Changes

- Add a `Typst: Toggle Zen Editing` command to the VS Code extension.
- Show the command in the Command Palette only when a Typst document is active.
- Delegate the layout transition to VS Code's built-in Zen Mode; do not mutate workspace or user settings.
- Keep the source document as the canonical representation and retain the existing LSP, undo/redo, and preview pipeline.
- Record the staged path toward parser-aware inline syntax presentation and richer visual editing.

## Capabilities

### New Capabilities

- `typst-zen-editing`: provide a Typst-scoped command for entering and leaving a focused authoring layout.

### Modified Capabilities

- None.

## Non-goals for this first slice

- Hiding or replacing Typst markup delimiters.
- Rich inline math, image, table, or other ProseMirror-like objects.
- A second document model, HTML-to-Typst round-tripping, or a new preview runtime.
- Copying source code, assets, or implementation details from the AGPL-licensed Texpile repository.

## Impact

- Adds one VS Code feature module and command contribution.
- No Rust/LSP protocol changes and no new runtime dependencies.
- Future syntax projection work requires a separate design decision because ordinary VS Code decorations do not remove source characters or provide a general bidirectional visual-document model.
