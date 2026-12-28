#import "mod.typ": *

#show: book-page.with(title: [Preview Feature])

Two ways of previewing a Typst document are provided:
- PDF Preview: let lsp export your PDF on typed, and open related PDF by your favorite PDF viewer.
- Web (SVG) Preview: use builtin preview feature.

Whenever you can get a web preview feature, it is recommended since it is much faster than PDF preview and provides bidirectional navigation feature, allowing jumping between the source code and the preview by clicking or lsp commands.

Preview uses the same compiler font, package, and certificate environment as ordinary editing and exporting. Configure that shared environment once in #cross-link("/feature/compiler-settings.typ", [Compiler Settings]).

= PDF Preview

For non-vscode clients, Neovim client as an example. One who uses `nvim-lspconfig` can place their configuration in the `servers.tinymist.settings` section. If you want to export PDF on typing and output files in `$root_dir/target` directory, please configure it like that:

```lua
return {
  -- add tinymist to lspconfig
  {
    "neovim/nvim-lspconfig",
    opts = {
      servers = {
        tinymist = {
          settings = {
            exportPdf = "onType",
            outputPath = "$root/target/$dir/$name",
          }
        },
      },
    },
  },
}
```

#pro-tip[
  === VSCode:

  The corresponding configuration should be placed in the `settings.json` file. For example:

  ```json
  {
    "tinymist.exportPdf": "onType",
    "tinymist.outputPath": "$root/target/$dir/$name"
  }
  ```
]

== Jumping between PDF and Source with SyncTeX

SyncTeX is how LaTeX editors and PDF viewers link a PDF to its sources. The following command also writes `main.synctex.gz` next to `main.pdf`:

```bash
tinymist compile --synctex path/to/main.typ
```

Viewers such as Evince, Okular, Skim, SumatraPDF and Zathura use this file to show the PDF position of an editor line (forward search) and to open the source line of a clicked point (backward search). Set them up as for LaTeX. For example, Skim's `displayline` tool runs forward search, and its Sync preferences name the editor for backward search.

Compared to the web preview, this shows the final PDF in a viewer of your choice and needs no language server, so it works with any editor that can run a command. In exchange, it jumps by line instead of by position, covers only text, and exports the whole PDF on each compilation. Generated text jumps to the source that Typst attributes it to: the output of `#lorem(50)` to the call, the content that a function such as `#let note() = [Note]` returns to the function's body. A heading is found where it is typeset, not in the `#outline()`; a running header that repeats it can still be found first. The text of a reference has no source and is skipped, and so is text that a clip hides entirely. A rounded or rotated clip counts as its bounding box, so text it hides can still catch clicks inside that box.

`--synctex` requires PDF output of all pages, so it cannot be combined with `--pages`. A compilation without `--synctex` leaves an existing `main.synctex.gz` in place, which then no longer matches the PDF. The `tinymist.exportPdf` setting does not write the file.

Also see:

- #github-link("/editors/vscode/Configuration.md")[VS Cod(e,ium): Tinymist Server Configuration]
- #github-link("/editors/neovim/Configuration.md")[Neovim: Tinymist Server Configuration]

= Builtin Preview Feature

== Using `tinymist.startDefaultPreview` Command (Since Tinymist v0.13.6) <default-preview>

You can use `tinymist.startDefaultPreview` command to start a preview instance without arguments. This is used for the
case where a client cannot pass arguments to the preview command, e.g. helix. Default Behaviors:
- The preview server listens on a random port.
- The colors are inverted according to the browser (usually also system) settings.
- The preview follows an inferred focused file from the requests from
  the client.
- The preview is opened in the default browser.

You can set the arguments to used by configuration `tinymist.preview.browsing.args` to *override* the default behavior. The default
value is `["--data-plane-host=127.0.0.1:0", "--invert-colors=auto", "--open"]`. Intentionally, the name of the configuration is *not* `tinymist.defaultPreviewArgs` or `tinymist.preview.defaultArgs` to avoid confusion.

== Running preview server in background (Since Tinymist v0.13.6) <background-preview>

You can start a preview instance in background with configuration:
```jsonc
{
  "tinymist.preview.background.enabled": true,
}
```

Default Behaviors:
- The preview server listens on `127.0.0.1:23635`.
- The colors are inverted according to the browser (usually also system) settings.
- The preview follows an inferred focused file from the requests from
  the client.

You can set the arguments to used by configuration `tinymist.preview.background.args` to *override* the default behavior. The default
value is `["--data-plane-host=127.0.0.1:23635", "--invert-colors=auto"]`. Example:

```jsonc
{
  "tinymist.preview.background.args": ["--data-plane-host=127.0.0.1:23635", "--invert-colors=never"],
}
```

== CLI Integration

```bash
typst-preview /abs-path/to/main.typ --partial-rendering
```

is equivalent to

```bash
tinymist preview /abs-path/to/main.typ --partial-rendering
```

== Editor Integration

#pro-tip[
  === VSCode:

  The preview feature is integrated into the tinymist extension.
]

#pro-tip[
  === Neovim:

  You may seek #link("https://github.com/chomosuke/typst-preview.nvim")[typst-preview.nvim] for the preview feature.
]

#pro-tip[
  === Emacs:

  You may seek #link("https://github.com/havarddj/typst-preview.el")[typst-preview.el] for the preview feature.
]

== `sys.inputs`

If the document is compiled by lsp, you can use `sys.inputs` to get the preview arguments:

```typ
#let preview-args = json(bytes(sys.inputs.at("x-preview", default: "{}")))
```

There is a `version` field in the `preview-args` object, which will increase when the scheme of the preview arguments is changed.

```typ
#let version = preview-args.at("version", default: 0)
#if version <= 1 {
  assert(preview-args.at("theme", default: "light") in ("light", "dark"))
}
```

== Developer Guide

See #link("https://enter-tainer.github.io/typst-preview/arch.html")[Typst-Preview Developer Guide].

=== Theme-aware template

The only two abstracted theme kinds are supported: `light` and `dark`. You can use the following code to get the theme:

```typ
#let preview-theme = preview-args.at("theme", default: "light")
```
