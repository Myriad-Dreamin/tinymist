#import "mod.typ": *

#show: book-page.with(title: [Command Line Interface (CLI)])

The difference between typst-cli and tinymist-cli is that the latter one focuses on the features requiring code analysis or helping the language server. For example, `tinymist-cli` also provides a `compile` command, but it doesn't provide a `query` or `watch` command, which are provided by `typst-cli`. This is because `tinymist compile` also collects and saves the compilation commands needed by the language server.

= Servers

== Starting a Language Server Following LSP Protocol

To start a language server following the #link("https://microsoft.github.io/language-server-protocol/")[Language Server Protocol], please use the following command:

```bash
tinymist lsp
```

Or simply runs the CLI without any arguments:

```bash
tinymist
```

== Starting a Preview Server

To start a preview server, please use the following command:

```bash
tinymist preview path/to/main.typ
```

See #link("https://enter-tainer.github.io/typst-preview/standalone.html")[Arguments].

== Starting a debug adapter Server Following DAP Protocol

To start a debug adapter following the #link("https://microsoft.github.io/debug-adapter-protocol//")[Debug Adapter Protocol], please use the following command:

```bash
tinymist dap
```

= Commands

== Compiling a Document

The `tinymist compile` command is compatible with `typst compile`:

```
tinymist compile path/to/main.typ
```

To save the compilation command to the lock file:

```bash
tinymist compile --save-lock path/to/main.typ
```

To save the compilation command to the lock file at the path `some/tinymist.lock`:

```bash
tinymist compile --lockfile some/tinymist.lock path/to/main.typ
```

The lock file feature is in development. It is to help the language server to understand the structure of your projects. See #github-link("/editors/vscode/Configuration.md#tinymistprojectresolution")[Configuration: tinymist.projectResolution].

=== Watching a Document

To compile and export again whenever a file the document depends on changes, add `--watch`:

```bash
tinymist compile --watch path/to/main.typ
```

The command runs until it is interrupted and keeps all other options, such as the output format. For each version it prints the diagnostics, followed by `compiled successfully` once the export is done, `compiled with errors` if there is nothing to export, or `export failed:` with the reason, for example if the output cannot be written. All of this goes to stderr. While the document has errors, the previous output stays in place.

To run a command after each export, for example to tell a PDF viewer to reload, add `--on-export`:

```bash
tinymist compile --watch --on-export ./reload-viewer path/to/main.typ
```

The command runs through the system shell, once per written file, with the absolute path of the file as its last argument and in the environment variable `TINYMIST_OUTPUT`. The path is appended to the command text, so to use it elsewhere or to add shell syntax such as `&`, call a script. The next export and `compiled successfully` wait until the command returns, so a program that keeps running, such as a viewer, must be started in the background by that script. If the command fails, the error is printed and watching continues.

Exports run one at a time. When a document changes faster than it can be exported, the intermediate versions are skipped and not reported.

== Running Tests

To run tests, you can use the `test` command, which is also compatible with `typst compile`:

```bash
tinymist test path/to/main.typ
```

The `test` command will defaultly run all the functions whose names are staring with `test-` related the the main file:

```typ
#let test-it() = []
```

See #cross-link("/feature/testing.typ")[Docs: Testing Features] for more information.

== Generating shell completion script

To generate a bash-compatible completion script:

```bash
tinymist completion bash
```

Available values for the shell parameter are `bash`, `elvish`, `fig`, `fish`, `powershell`, `zsh`, and `nushell`.

== Logging

By default, logging is set to `INFO` for LSP and DAP modes, and `WARN` otherwise.
This can be overridden with `--verbose` for `preview` and `test`.

You can use more granular overrides by setting `TINYMIST_LOG` in the environment, or passing
it as an argument with `tinymist --log-filter`.
Note that to override tinymist itself you will need to override individual modules; for
example `tinymist --log-filter tinymist_preview=debug preview main.typ`.
