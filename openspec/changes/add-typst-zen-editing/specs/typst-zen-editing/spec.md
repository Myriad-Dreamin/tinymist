## ADDED Requirements

### Requirement: Typst-scoped Zen Editing layout

The VS Code extension MUST provide a command that toggles the host editor's native Zen Mode when a Typst document is active. The command MUST NOT modify the Typst document contents or write editor settings.

#### Scenario: Toggle Zen Editing from a Typst document

- **WHEN** a user invokes `Typst: Toggle Zen Editing` while a Typst document is active
- **THEN** the extension invokes VS Code's native Zen Mode toggle
- **AND** the Typst document contents remain unchanged

#### Scenario: Invoke without an active Typst document

- **WHEN** a user invokes the command without an active Typst document
- **THEN** the extension displays a warning
- **AND** it does not change the editor layout

#### Scenario: Command Palette discoverability

- **WHEN** a Typst document is the active resource
- **THEN** the command is available in the Command Palette
- **WHEN** a non-Typst resource is active
- **THEN** the command is hidden from the Command Palette
