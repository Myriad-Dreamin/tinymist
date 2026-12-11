## Goals

1. Deliver a small, reversible authoring-layout improvement without disturbing Tinymist's existing editor behavior.
2. Keep Typst source as the only canonical document representation in this phase.
3. Reuse VS Code and Tinymist capabilities rather than introducing another editor runtime prematurely.
4. Keep the implementation independently authored and compatible with the repository's licensing goals.

## Phase 1: Native Zen Layout

The extension registers `tinymist.toggleZenEditing` when its normal feature activation table runs. The command is visible in the Command Palette only for an active Typst document. It validates the active document and invokes VS Code's built-in `workbench.action.toggleZenMode` command.

No editor settings are written or overridden by Texpst. Users retain control over the native Zen Mode preferences (centered layout, status bar, activity bar, line numbers, and related options). Invoking the command again exits the mode using the host's normal behavior.

The command is deliberately scoped to desktop VS Code in this first slice. A future web extension integration should be added only after verifying the web host's Zen Mode behavior and command availability.

## Why Inline Concealment Is Not Included Yet

A `TextEditorDecorationType` can style source ranges, but it does not provide a supported general mechanism to remove the original source characters and collapse their layout width. Painting delimiters transparent would leave gaps; regular-expression replacement would be unsafe around nested Typst syntax, code/math regions, comments, malformed input, and Unicode/IME edits.

Texpile-style syntax concealment therefore needs a parser-backed projection layer with explicit source spans and cursor/selection mapping. That is a distinct architectural step, not something to fake with decorations.

## Next Architectural Stage

Before implementing inline concealment or rich visual objects:

- Reuse Typst's parser/CST and source spans as the authority for syntax classification.
- Keep the LSP-backed source document canonical.
- Define a projection contract from source ranges to visible inline elements, including selection, cursor, composition/IME, and malformed-syntax behavior.
- Decide whether the richer visual surface is a custom editor/webview or a separate editor frontend; do not silently introduce a second mutable document model.
- Route all edits back through a validated source-edit transaction so undo/redo, diagnostics, preview, and Git diffs remain source-based.
- Preserve unsupported or ambiguous syntax as editable raw-source islands.

## Licensing

This implementation contains no copied Texpile source or assets. Any future dependency, parser binding, asset, or code reuse must receive an explicit license and provenance review before adoption.
