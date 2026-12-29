use std::io::Read;
use std::path::Path;

use tinymist_std::path::PathClean;

use crate::artifact::{cli, GIT_ROOT};

macro_rules! apply_common_filters {
    {} => {
        let mut settings = insta::Settings::clone_current();
        // Env redaction
        // [env: key=value]
        settings.add_filter(r"\[env:\s*([^=]+)=[^\]]*\]", "[env: $1=REDACTED]");
        settings.add_filter(r"tinymist.exe", "tinymist");
        let _bound = settings.bind_to_scope();
    }
}

#[test]
fn test_probe() {
    insta_cmd::assert_cmd_snapshot!(cli().arg("probe"), @"
    success: true
    exit_code: 0
    ----- stdout -----

    ----- stderr -----
    ");
}

#[test]
fn test_help() {
    apply_common_filters!();
    insta_cmd::assert_cmd_snapshot!(cli().arg("--help"), @"
    success: true
    exit_code: 0
    ----- stdout -----
    An integrated language service for Typst.

    Usage: tinymist [OPTIONS] [COMMAND]

    Commands:
      probe       Probe existence (Nop run)
      lsp         Run language server
      dap         Run debug adapter
      preview     Run preview server
      compile     Run compile command like `typst-cli compile`
      lint        Run Tinymist lint checks
      package     Run package tools
      completion  Generate completion script to stdout
      test        Test a document and give summary
      help        Print this message or the help of the given subcommand(s)

    Options:
          --log-filter <LOG_FILTER>  Configure log filter of tinymist [env: TINYMIST_LOG=REDACTED]
      -h, --help                     Print help
      -V, --version                  Print version

    ----- stderr -----
    ");
}

#[test]
fn test_help_lsp() {
    apply_common_filters!();
    insta_cmd::assert_cmd_snapshot!(cli().arg("lsp").arg("--help"), @r#"
    success: true
    exit_code: 0
    ----- stdout -----
    Run language server

    Usage: tinymist lsp [OPTIONS]

    Options:
          --mirror <FILE>
              Mirror the stdin to the file
              
              [default: ""]

          --replay <FILE>
              Replay input from the file
              
              [default: ""]

          --font-path <DIR>
              Add additional directories that are recursively searched for fonts.
              
              If multiple paths are specified, they are separated by the system's path separator (`:` on
              Unix-like systems and `;` on Windows).
              
              [env: TYPST_FONT_PATHS=REDACTED]

          --ignore-system-fonts
              Ensure system fonts won't be searched, unless explicitly included via `--font-path`

      -h, --help
              Print help (see a summary with '-h')

    ----- stderr -----
    "#);
}

#[test]
fn test_help_compile_alias() {
    apply_common_filters!();
    insta_cmd::assert_cmd_snapshot!(cli().arg("c").arg("--help"), @"
    success: true
    exit_code: 0
    ----- stdout -----
    Run compile command like `typst-cli compile`

    Usage: tinymist compile [OPTIONS] <INPUT> [OUTPUT]

    Arguments:
      <INPUT>
              Specify the path to input Typst file

      [OUTPUT]
              Provide the path to output file (PDF, PNG, SVG, or HTML). Use `-` to write output to
              stdout.
              
              For output formats emitting one file per page (PNG & SVG), a page number template must be
              present if the source document renders to multiple pages. Use `{p}` for page numbers,
              `{0p}` for zero padded page numbers and `{t}` for page count. For example,
              `page-{0p}-of-{t}.png` creates `page-01-of-10.png`, `page-02-of-10.png`, and so on.

    Options:
          --name <NAME>
              Give a task name to the document

          --root <DIR>
              Configure the project root (for absolute paths). If the path is relative, it will be
              resolved relative to the current working directory (PWD)
              
              [env: TYPST_ROOT=REDACTED]

          --input <key=value>
              Add a string key-value pair visible through `sys.inputs`

          --font-path <DIR>
              Add additional directories that are recursively searched for fonts.
              
              If multiple paths are specified, they are separated by the system's path separator (`:` on
              Unix-like systems and `;` on Windows).
              
              [env: TYPST_FONT_PATHS=REDACTED]

          --ignore-system-fonts
              Ensure system fonts won't be searched, unless explicitly included via `--font-path`

          --package-path <DIR>
              Specify a custom path to local packages, defaults to system-dependent location
              
              [env: TYPST_PACKAGE_PATH=REDACTED]

          --package-cache-path <DIR>
              Specify a custom path to package cache, defaults to system-dependent location
              
              [env: TYPST_PACKAGE_CACHE_PATH=REDACTED]

          --when <WHEN>
              Configure when to run the task

              Possible values:
              - never:              Never watch to run task
              - onSave:             Run task on saving the document, i.e. on `textDocument/didSave`
                events
              - onType:             Run task on typing, i.e. on `textDocument/didChange` events
              - onDocumentHasTitle: *DEPRECATED* Run task when a document has a title and on saved,
                which is useful to filter out template files
              - script:             Checks by running a typst script

      -f, --format <FORMAT>
              Specify the format of the output file, inferred from the extension by default

              Possible values:
              - pdf:    Export to PDF
              - png:    Export to PNG
              - svg:    Export to SVG
              - html:   Export to HTML
              - bundle: Export to Bundle

          --pages <PAGES>
              Specify which pages to export. When unspecified, all pages are exported.
              
              Pages to export are separated by commas, and can be either simple page numbers (e.g. '2,5'
              to export only pages 2 and 5) or page ranges (e.g. '2,3-6,8-' to export page 2, pages 3 to
              6 (inclusive), page 8 and any pages after it).
              
              Page numbers are one-indexed and correspond to physical page numbers in the document
              (therefore not being affected by the document's page counter).

          --pdf-standard <STANDARD>
              Specify the PDF standards that Typst will enforce conformance with.
              
              If multiple standards are specified, they are separated by commas.

              Possible values:
              - 1.4:  PDF 1.4
              - 1.5:  PDF 1.5
              - 1.6:  PDF 1.6
              - 1.7:  PDF 1.7
              - 2.0:  PDF 2.0
              - a-1b: PDF/A-1b
              - a-1a: PDF/A-1a
              - a-2b: PDF/A-2b
              - a-2u: PDF/A-2u
              - a-2a: PDF/A-2a
              - a-3b: PDF/A-3b
              - a-3u: PDF/A-3u
              - a-3a: PDF/A-3a
              - a-4:  PDF/A-4
              - a-4f: PDF/A-4f
              - a-4e: PDF/A-4e
              - ua-1: PDF/UA-1

          --no-pdf-tags
              By default, even when not producing a `PDF/UA-1` document, a tagged PDF document is
              written to provide a baseline of accessibility. In some circumstances (for example when
              trying to reduce the size of a document) it can be desirable to disable tagged PDF

          --synctex
              Write a `.synctex.gz` file next to the PDF, mapping PDF positions to source lines for
              viewers such as Skim or Okular. Only for PDF output of all pages

          --ppi <PPI>
              Specify the PPI (pixels per inch) to use for PNG export
              
              [default: 144]

          --save-lock
              Save the compilation arguments to the lock file. If `--lockfile` is not set, the lock file
              will be saved in the cwd

          --lockfile <LOCKFILE>
              Specify the path to the lock file. If the path is set, the lockfile will be saved
              (--save-lock)

      -h, --help
              Print help (see a summary with '-h')

    ----- stderr -----
    ");
}

#[test]
fn test_help_compile() {
    apply_common_filters!();
    insta_cmd::assert_cmd_snapshot!(cli().arg("compile").arg("--help"), @"
    success: true
    exit_code: 0
    ----- stdout -----
    Run compile command like `typst-cli compile`

    Usage: tinymist compile [OPTIONS] <INPUT> [OUTPUT]

    Arguments:
      <INPUT>
              Specify the path to input Typst file

      [OUTPUT]
              Provide the path to output file (PDF, PNG, SVG, or HTML). Use `-` to write output to
              stdout.
              
              For output formats emitting one file per page (PNG & SVG), a page number template must be
              present if the source document renders to multiple pages. Use `{p}` for page numbers,
              `{0p}` for zero padded page numbers and `{t}` for page count. For example,
              `page-{0p}-of-{t}.png` creates `page-01-of-10.png`, `page-02-of-10.png`, and so on.

    Options:
          --name <NAME>
              Give a task name to the document

          --root <DIR>
              Configure the project root (for absolute paths). If the path is relative, it will be
              resolved relative to the current working directory (PWD)
              
              [env: TYPST_ROOT=REDACTED]

          --input <key=value>
              Add a string key-value pair visible through `sys.inputs`

          --font-path <DIR>
              Add additional directories that are recursively searched for fonts.
              
              If multiple paths are specified, they are separated by the system's path separator (`:` on
              Unix-like systems and `;` on Windows).
              
              [env: TYPST_FONT_PATHS=REDACTED]

          --ignore-system-fonts
              Ensure system fonts won't be searched, unless explicitly included via `--font-path`

          --package-path <DIR>
              Specify a custom path to local packages, defaults to system-dependent location
              
              [env: TYPST_PACKAGE_PATH=REDACTED]

          --package-cache-path <DIR>
              Specify a custom path to package cache, defaults to system-dependent location
              
              [env: TYPST_PACKAGE_CACHE_PATH=REDACTED]

          --when <WHEN>
              Configure when to run the task

              Possible values:
              - never:              Never watch to run task
              - onSave:             Run task on saving the document, i.e. on `textDocument/didSave`
                events
              - onType:             Run task on typing, i.e. on `textDocument/didChange` events
              - onDocumentHasTitle: *DEPRECATED* Run task when a document has a title and on saved,
                which is useful to filter out template files
              - script:             Checks by running a typst script

      -f, --format <FORMAT>
              Specify the format of the output file, inferred from the extension by default

              Possible values:
              - pdf:    Export to PDF
              - png:    Export to PNG
              - svg:    Export to SVG
              - html:   Export to HTML
              - bundle: Export to Bundle

          --pages <PAGES>
              Specify which pages to export. When unspecified, all pages are exported.
              
              Pages to export are separated by commas, and can be either simple page numbers (e.g. '2,5'
              to export only pages 2 and 5) or page ranges (e.g. '2,3-6,8-' to export page 2, pages 3 to
              6 (inclusive), page 8 and any pages after it).
              
              Page numbers are one-indexed and correspond to physical page numbers in the document
              (therefore not being affected by the document's page counter).

          --pdf-standard <STANDARD>
              Specify the PDF standards that Typst will enforce conformance with.
              
              If multiple standards are specified, they are separated by commas.

              Possible values:
              - 1.4:  PDF 1.4
              - 1.5:  PDF 1.5
              - 1.6:  PDF 1.6
              - 1.7:  PDF 1.7
              - 2.0:  PDF 2.0
              - a-1b: PDF/A-1b
              - a-1a: PDF/A-1a
              - a-2b: PDF/A-2b
              - a-2u: PDF/A-2u
              - a-2a: PDF/A-2a
              - a-3b: PDF/A-3b
              - a-3u: PDF/A-3u
              - a-3a: PDF/A-3a
              - a-4:  PDF/A-4
              - a-4f: PDF/A-4f
              - a-4e: PDF/A-4e
              - ua-1: PDF/UA-1

          --no-pdf-tags
              By default, even when not producing a `PDF/UA-1` document, a tagged PDF document is
              written to provide a baseline of accessibility. In some circumstances (for example when
              trying to reduce the size of a document) it can be desirable to disable tagged PDF

          --synctex
              Write a `.synctex.gz` file next to the PDF, mapping PDF positions to source lines for
              viewers such as Skim or Okular. Only for PDF output of all pages

          --ppi <PPI>
              Specify the PPI (pixels per inch) to use for PNG export
              
              [default: 144]

          --save-lock
              Save the compilation arguments to the lock file. If `--lockfile` is not set, the lock file
              will be saved in the cwd

          --lockfile <LOCKFILE>
              Specify the path to the lock file. If the path is set, the lockfile will be saved
              (--save-lock)

      -h, --help
              Print help (see a summary with '-h')

    ----- stderr -----
    ");
}

#[test]
fn test_help_preview() {
    apply_common_filters!();
    insta_cmd::assert_cmd_snapshot!(cli().arg("preview").arg("--help"), @r#"
    success: true
    exit_code: 0
    ----- stdout -----
    Run preview server

    Usage: tinymist preview [OPTIONS] [INPUT]

    Arguments:
      [INPUT]
              Specify the path to input Typst file. If the path is relative, it will be resolved
              relative to the current working directory (PWD)

    Options:
          --format <FORMAT>
              Configure the preview output format.
              
              `tinymist preview` does not write an output file, so this selects the Typst compilation
              target used by the live preview.

              Possible values:
              - paged:  The current export target is for PDF, PNG, and SVG export
              - html:   The current export target is for HTML export
              - bundle: The current export target is for bundle export
              
              [default: paged]

          --preview-mode <MODE>
              Configure the preview mode

              Possible values:
              - document: Would like to preview a regular document
              - slide:    Would like to preview slides
              
              [default: document]

          --page-title <TITLE>
              Set the preview page title.
              
              If not specified, the title falls back to the input filename when available, or otherwise
              to `"Typst Preview"`.

          --partial-rendering <ENABLE_PARTIAL_RENDERING>
              Only render visible part of the document.
              
              This can improve performance but still being experimental.
              
              [possible values: true, false]

          --invert-colors <INVERT_COLORS>
              Configure the way to invert colors of the preview.
              
              This is useful for dark themes without cost.
              
              Please note you could see the original colors when you hover elements in the preview.
              
              It is also possible to specify strategy to each element kind by an object map in JSON
              format.
              
              Possible element kinds: - `image`: Images in the preview. - `rest`: Rest elements in the
              preview.
              
              By default, the preview will never invert colors.
              
              ## Example
              
              By string:
              
              ```shell --invert-colors=auto ```
              
              By element:
              
              ```shell --invert-colors='{"rest": "always", "image": "never"}' ```

          --root <DIR>
              Configure the project root (for absolute paths)

          --font-path <DIR>
              Add additional directories that are recursively searched for fonts.
              
              If multiple paths are specified, they are separated by the system's path separator (`:` on
              Unix-like systems and `;` on Windows).
              
              [env: TYPST_FONT_PATHS=REDACTED]

          --ignore-system-fonts
              Ensure system fonts won't be searched, unless explicitly included via `--font-path`

          --package-path <DIR>
              Specify a custom path to local packages, defaults to system-dependent location
              
              [env: TYPST_PACKAGE_PATH=REDACTED]

          --package-cache-path <DIR>
              Specify a custom path to package cache, defaults to system-dependent location
              
              [env: TYPST_PACKAGE_CACHE_PATH=REDACTED]

          --pdf-standard <STANDARD>
              Specify the PDF standards that Typst will enforce conformance with.
              
              If multiple standards are specified, they are separated by commas.

              Possible values:
              - 1.4:  PDF 1.4
              - 1.5:  PDF 1.5
              - 1.6:  PDF 1.6
              - 1.7:  PDF 1.7
              - 2.0:  PDF 2.0
              - a-1b: PDF/A-1b
              - a-1a: PDF/A-1a
              - a-2b: PDF/A-2b
              - a-2u: PDF/A-2u
              - a-2a: PDF/A-2a
              - a-3b: PDF/A-3b
              - a-3u: PDF/A-3u
              - a-3a: PDF/A-3a
              - a-4:  PDF/A-4
              - a-4f: PDF/A-4f
              - a-4e: PDF/A-4e
              - ua-1: PDF/UA-1

          --no-pdf-tags
              By default, even when not producing a `PDF/UA-1` document, a tagged PDF document is
              written to provide a baseline of accessibility. In some circumstances (for example when
              trying to reduce the size of a document) it can be desirable to disable tagged PDF

          --ppi <PPI>
              Specify the PPI (pixels per inch) to use for PNG export
              
              [default: 144]

          --features <FEATURES>
              Enable in-development features that may be changed or removed at any time

              Possible values:
              - html:        The HTML feature
              - a11y-extras: The A11yExtras feature
              - bundle:      The bundle export feature
              
              [env: TYPST_FEATURES=REDACTED]

          --input <key=value>
              Add a string key-value pair visible through `sys.inputs`.
              
              ### Examples
              
              Tell the script that `sys.inputs.foo` is `"bar"` (type: `str`).
              
              ```bash tinymist compile --input foo=bar ```

          --cert <CERT_PATH>
              Specify the path to CA certificate file for network access, especially for downloading
              typst packages
              
              [env: TYPST_CERT=REDACTED]

          --host <HOST>
              (Deprecated) Configure (File) Host address for the preview server.
              
              Note: if it equals to `data_plane_host`, same address will be used.
              
              [default: ""]

          --open
              Open the preview in the browser after compilation. If `--no-open` is set, this flag will
              be ignored

          --no-open
              Don't open the preview in the browser after compilation. If `--open` is set as well, this
              flag will win

          --verbose
              Emit INFO level logging. The default is WARN

      -h, --help
              Print help (see a summary with '-h')

    ----- stderr -----
    "#);
}
#[test]
fn test_compile() {
    const INPUT_REL: &str = "tests/workspaces/individuals/tiny.typ";

    std::env::set_var("RUST_BACKTRACE", "full");
    let cwd = GIT_ROOT.clone();
    let root = cwd.join("target/e2e/tinymist-cli");

    std::env::set_current_dir(&cwd).expect("should change current directory");
    tinymist_std::fs::paths::temp_dir_in(root, |tmp| {
        let abs_out = tmp.clean();
        let rel_out = abs_out.strip_prefix(&cwd).expect("path should be stripped");

        assert!(cwd.is_absolute(), "cwd should be absolute {cwd:?}");
        assert!(abs_out.is_absolute(), "abs_out should be absolute {abs_out:?}");
        assert!(rel_out.is_relative(), "rel_out should be relative {rel_out:?}");

        // absolute INPUT, absolute OUTPUT
        insta_cmd::assert_cmd_snapshot!(cli().arg("compile").arg(cwd.join(INPUT_REL)).arg(abs_out.join("test1.pdf")), @"
        success: true
        exit_code: 0
        ----- stdout -----

        ----- stderr -----
        ");
        // absolute INPUT, relative OUTPUT
        insta_cmd::assert_cmd_snapshot!(cli().arg("compile").arg(cwd.join(INPUT_REL)).arg(rel_out.join("test2.pdf")), @"
        success: true
        exit_code: 0
        ----- stdout -----

        ----- stderr -----
        ");
        // relative INPUT, absolute OUTPUT
        insta_cmd::assert_cmd_snapshot!(cli().arg("compile").arg(INPUT_REL).arg(abs_out.join("test3.pdf")), @"
        success: true
        exit_code: 0
        ----- stdout -----

        ----- stderr -----
        ");
        // relative INPUT, relative OUTPUT
        insta_cmd::assert_cmd_snapshot!(cli().arg("compile").arg(INPUT_REL).arg(rel_out.join("test4.pdf")), @"
        success: true
        exit_code: 0
        ----- stdout -----

        ----- stderr -----
        ");

        for i in 1..=4 {
            let output = rel_out.join(format!("test{i}.pdf"));
            assert!(output.exists(), "output file should exist: {output:?}");
        }

        Ok(())
    })
    .expect("test should succeed");
}

#[test]
fn test_compile_alias() {
    const INPUT_REL: &str = "tests/workspaces/individuals/tiny.typ";

    std::env::set_var("RUST_BACKTRACE", "full");
    let cwd = GIT_ROOT.clone();
    let root = cwd.join("target/e2e/tinymist-cli");

    std::env::set_current_dir(&cwd).expect("should change current directory");
    tinymist_std::fs::paths::temp_dir_in(root, |tmp| {
        let abs_out = tmp.clean();
        let rel_out = abs_out.strip_prefix(&cwd).expect("path should be stripped");

        assert!(cwd.is_absolute(), "cwd should be absolute {cwd:?}");
        assert!(abs_out.is_absolute(), "abs_out should be absolute {abs_out:?}");
        assert!(rel_out.is_relative(), "rel_out should be relative {rel_out:?}");

        // Test the 'c' alias with relative INPUT and OUTPUT
        insta_cmd::assert_cmd_snapshot!(cli().arg("c").arg(INPUT_REL).arg(rel_out.join("test_alias.pdf")), @"
        success: true
        exit_code: 0
        ----- stdout -----

        ----- stderr -----
        ");

        let output = rel_out.join("test_alias.pdf");
        assert!(output.exists(), "output file should exist: {output:?}");

        Ok(())
    })
    .expect("test should succeed");
}

#[test]
fn test_compile_save_lock() {
    let cwd = GIT_ROOT.clone();
    let root = cwd.join("target/e2e/tinymist-cli");

    tinymist_std::fs::paths::temp_dir_in(root, |tmp| {
        // Fails to compile unless `--input k=v` reaches `sys.inputs`.
        std::fs::write(tmp.join("main.typ"), "#sys.inputs.k\n")?;

        // Font paths from the environment would end up in the lock.
        let mut cmd = cli();
        cmd.current_dir(tmp).env_remove("TYPST_FONT_PATHS");
        insta_cmd::assert_cmd_snapshot!(cmd.args(["compile", "--save-lock", "--input", "k=v", "main.typ"]), @"
        success: true
        exit_code: 0
        ----- stdout -----

        ----- stderr -----
        ");

        let lock = std::fs::read_to_string(tmp.join("tinymist.lock"))?;
        insta::assert_snapshot!(lock, @r#"
        # This file is automatically @generated by tinymist.
        # It is not intended for manual editing.
        version = "0.1.0-beta0"

        [[document]]
        id = "file:main.typ"
        inputs = [["k", "v"]]
        main = "file:main.typ"
        system-fonts = true

        [[route]]
        id = "file:main.typ"
        priority = 256

        [[task]]
        document = "file:main.typ"
        id = "file:main.typ"
        type = "export-pdf"
        when = "never"
        "#);

        Ok(())
    })
    .expect("test should succeed");
}

/// Reads a SyncTeX file, which is gzip-compressed text.
fn read_synctex(path: &Path) -> String {
    let file = std::fs::File::open(path).expect("synctex file should exist");
    let mut text = String::new();
    flate2::read::GzDecoder::new(file)
        .read_to_string(&mut text)
        .expect("synctex file should be gzip-compressed text");
    text
}

/// Scaled points, the unit of SyncTeX coordinates.
fn sp(pt: f64) -> i64 {
    (pt * 65536.0 * 72.27 / 72.0).round() as i64
}

/// An hbox record `(tag,line:x,y:width,height,depth`.
#[derive(Debug)]
struct HBox {
    line: usize,
    x: i64,
    y: i64,
    width: i64,
    height: i64,
    depth: i64,
}

fn hbox(record: &str) -> HBox {
    let (_, rest) = record.split_once(',').expect("record should have a tag");
    let mut fields = rest.split([':', ',']);
    let mut field = || fields.next().expect("record should have all fields");
    HBox {
        line: field().parse().expect("line"),
        x: field().parse().expect("x"),
        y: field().parse().expect("y"),
        width: field().parse().expect("width"),
        height: field().parse().expect("height"),
        depth: field().parse().expect("depth"),
    }
}

/// The hbox records of each page.
fn hboxes_by_page(text: &str) -> Vec<Vec<HBox>> {
    let mut pages = Vec::new();
    for line in text.lines() {
        if line.starts_with('{') {
            pages.push(Vec::new());
        } else if line.starts_with('(') {
            pages
                .last_mut()
                .expect("hbox inside a page")
                .push(hbox(line));
        }
    }
    pages
}

/// Compiles `main.typ`, with the given extra files, to a PDF with a SyncTeX
/// file, and returns that file's text.
fn compile_synctex(files: &[(&str, &str)]) -> String {
    let root = GIT_ROOT.join("target/e2e/tinymist-cli");
    let mut text = String::new();
    tinymist_std::fs::paths::temp_dir_in(root, |tmp| {
        let tmp = tmp.clean();
        for (name, content) in files {
            std::fs::write(tmp.join(name), content).expect("should write the source");
        }

        let out = tmp.join("main.pdf");
        let status = cli()
            .arg("compile")
            .arg("--synctex")
            .arg(tmp.join("main.typ"))
            .arg(&out)
            .status();
        assert!(status.expect("should run").success());

        text = read_synctex(&out.with_extension("synctex.gz"));
        Ok(())
    })
    .expect("test should succeed");
    text
}

#[test]
fn test_compile_synctex_records() {
    const SOURCE: &str = "\
#set page(width: 300pt, height: 300pt, margin: 0pt)
#outline()

= Alpha

first source line
second source line

#place(top + left, dx: 100pt, dy: 200pt, scale(200%, origin: top + left)[Scaled])
#place(top + left, dx: 0pt, dy: 250pt)[Scaled]
#place(top + left, dx: 250pt, dy: 20pt, rotate(90deg, origin: top + left)[Rotated text])
";
    const HEADING: usize = 4;
    const FIRST: usize = 6;
    const SECOND: usize = 7;
    const SCALED: usize = 9;
    const UNSCALED: usize = 10;
    const ROTATED: usize = 11;

    let text = compile_synctex(&[("main.typ", SOURCE)]);
    let hboxes = text
        .lines()
        .filter(|l| l.starts_with('('))
        .map(hbox)
        .collect::<Vec<_>>();
    let on_line = |line| hboxes.iter().filter(|h| h.line == line).collect::<Vec<_>>();
    let only = |line| match on_line(line)[..] {
        [hbox] => hbox,
        _ => panic!("one record on line {line}: {hboxes:?}"),
    };

    // The outline renders "Alpha" as well, with the heading's span.
    only(HEADING);

    // One typeset line from two source lines gives one record per source line.
    let (first, second) = (only(FIRST), only(SECOND));
    assert_eq!(first.y, second.y, "both on the same typeset line");
    assert!(first.x < second.x, "second source line further right");

    // The scaled text sits at the place offset, not at the origin of its group,
    // and its box is scaled as well.
    let (scaled, unscaled) = (only(SCALED), only(UNSCALED));
    assert_eq!(scaled.x, sp(100.0));
    assert!(scaled.y > sp(200.0), "baseline below the place offset");
    for (big, small) in [
        (scaled.width, unscaled.width),
        (scaled.height, unscaled.height),
    ] {
        assert!(
            (big - 2 * small).abs() <= 2,
            "scaled twice: {scaled:?} {unscaled:?}"
        );
    }

    // Text turned upright gives a box taller than wide.
    let rotated = only(ROTATED);
    assert!(
        rotated.width < rotated.height + rotated.depth,
        "{rotated:?}"
    );
}

#[test]
fn test_compile_synctex_generated_text() {
    // Text that an expression generates maps to the expression, not to the
    // source after it. The reference on page 2 renders with detached spans, so
    // that page has no record.
    const SOURCE: &str = "\
#set page(width: 300pt, height: 300pt, margin: 10pt)
#(\"ABCDEFGHIJ\" * 10)

// comment a
// comment b

#lorem(80)

#set heading(numbering: \"1.\")
= Alpha <a>
#pagebreak()
@a
";
    const GENERATED: usize = 2;
    const LOREM: usize = 7;
    const HEADING: usize = 10;

    let pages = hboxes_by_page(&compile_synctex(&[("main.typ", SOURCE)]));
    assert_eq!(pages.len(), 2, "{pages:?}");
    for hbox in pages.iter().flatten() {
        assert!(
            [GENERATED, LOREM, HEADING].contains(&hbox.line),
            "no record on other lines: {pages:?}"
        );
    }

    // Every typeset line of the paragraph has a record, up to the last.
    let mut lorem_lines = pages[0]
        .iter()
        .filter(|hbox| hbox.line == LOREM)
        .map(|hbox| hbox.y)
        .collect::<Vec<_>>();
    lorem_lines.dedup();
    assert!(
        lorem_lines.len() >= 4,
        "lorem covers several lines: {pages:?}"
    );

    assert!(
        pages[0].iter().any(|hbox| hbox.line == GENERATED),
        "{pages:?}"
    );
    assert!(pages[1].is_empty(), "{pages:?}");
}

#[test]
fn test_compile_synctex_unmapped_pages() {
    // A page without text has no box, rather than one with an invented
    // location; later pages keep theirs.
    let text = compile_synctex(&[
        (
            "main.typ",
            "#rect()\n#pagebreak()\n#include \"chapter.typ\"\n",
        ),
        ("chapter.typ", "Chapter first line\n"),
    ]);
    assert!(text.contains("\n{1\n}1\n{2\n[1,1:"), "{text}");
    assert_eq!(hboxes_by_page(&text)[1].len(), 1, "{text}");

    let text = compile_synctex(&[("main.typ", "#rect()\n")]);
    assert!(!text.contains("Input:"), "{text}");
    assert!(text.contains("\nContent:\n{1\n}1\nPostamble:\n"), "{text}");
}

#[test]
fn test_compile_synctex_clipped_text() {
    // Clipped text keeps only its visible part: wholly hidden text has no
    // record, and partly hidden text a box within the clip. Nested clips
    // intersect: the inner one alone would show the whole word.
    const SOURCE: &str = "\
#set page(width: 300pt, height: 300pt, margin: 0pt)
#place(top + left, dx: 65pt, dy: 20pt)[The visible line is here.]
#place(top + left, dx: 0pt, dy: 20pt, box(width: 12pt, height: 20pt, clip: true)[#place(top + left, dx: 80pt)[Hidden]])
#place(top + left, dx: 10pt, dy: 100pt, box(width: 20pt, height: 20pt, clip: true)[Partlyhidden])
#place(top + left, dx: 10pt, dy: 150pt, box(width: 20pt, height: 20pt, clip: true, box(width: 200pt, height: 20pt, clip: true)[Nestedpartlyhidden]))
";
    const VISIBLE: usize = 2;
    const HIDDEN: usize = 3;
    const PARTLY: usize = 4;
    const NESTED: usize = 5;

    let text = compile_synctex(&[("main.typ", SOURCE)]);
    let hboxes = hboxes_by_page(&text).remove(0);
    let on_line = |line| hboxes.iter().filter(|h| h.line == line).collect::<Vec<_>>();

    assert_eq!(on_line(VISIBLE).len(), 1, "{hboxes:?}");
    assert!(on_line(HIDDEN).is_empty(), "{hboxes:?}");
    for (line, x) in [(PARTLY, 10.0), (NESTED, 10.0)] {
        let [hbox] = on_line(line)[..] else {
            panic!("one record on line {line}: {hboxes:?}");
        };
        assert_eq!(hbox.x, sp(x), "{hbox:?}");
        assert!(hbox.width <= sp(20.0), "within the clip: {hbox:?}");
    }
}

#[test]
fn test_compile_synctex_long_outline() {
    // The outline breaks across pages. Typst then lays out the footnote, the
    // cell beside it and the page headers before the tag that ends the entry at
    // the break. Only the entries themselves have no record.
    const SOURCE: &str = "\
#set page(width: 300pt, height: 120pt, margin: 20pt, header: [Header])
Preface.#footnote[A note.]
#let title = [Passed as variable]
#grid(columns: 2, outline(title: none), [
  Text beside the outline.
])
#pagebreak()
= One
= Two with `raw` and $x$
#heading(title)
= Four
= Five
= Six
= Seven
";
    const HEADER: usize = 1;
    const FOOTNOTE: usize = 2;
    const TITLE: usize = 3;
    const BESIDE: usize = 5;
    const HEADINGS: [usize; 6] = [8, 9, 11, 12, 13, 14];

    let pages = hboxes_by_page(&compile_synctex(&[("main.typ", SOURCE)]));
    let pages_of = |line| {
        let on_page = |page: &Vec<HBox>| page.iter().any(|hbox| hbox.line == line);
        (1..=pages.len())
            .filter(|number| on_page(&pages[number - 1]))
            .collect::<Vec<_>>()
    };

    let last_outline_page = pages_of(HEADINGS[0])[0] - 1;
    assert!(last_outline_page >= 2, "the outline breaks: {pages:?}");
    assert_eq!(pages_of(HEADER), (1..=pages.len()).collect::<Vec<_>>());
    let footnote = pages[0].iter().filter(|hbox| hbox.line == FOOTNOTE);
    assert!(footnote.count() >= 2, "text and footnote: {pages:?}");
    assert_eq!(pages_of(BESIDE), [1], "{pages:?}");
    for line in HEADINGS.into_iter().chain([TITLE]) {
        let [page] = pages_of(line)[..] else {
            panic!("heading on line {line} is on one page: {pages:?}");
        };
        assert!(page > last_outline_page, "not in the outline: {pages:?}");
    }
}

#[test]
fn test_compile_synctex_clipped_outline() {
    // The last entry of the outline ends in the second column, which is clipped
    // away entirely. The text after the box must keep its records.
    const SOURCE: &str = "\
#set page(width: 300pt, height: 200pt, margin: 20pt)
#box(width: 50%, clip: true, box(width: 200%, height: 60pt, columns(2, block(clip: true, outline()))))

After the box.
#pagebreak()
= One
= Two
= Three
= Four
= Five
";
    let pages = hboxes_by_page(&compile_synctex(&[("main.typ", SOURCE)]));
    let lines = |page: usize| pages[page].iter().map(|hbox| hbox.line).collect::<Vec<_>>();
    assert_eq!(lines(0), [2, 4], "{pages:?}");
    assert_eq!(lines(1), [6, 7, 8, 9, 10], "{pages:?}");
}

#[test]
fn test_compile_synctex_bleed() {
    // The PDF page includes the bleed, and the page content starts after the
    // left and top bleed; the records must match.
    const SOURCE: &str = "\
#set page(width: 150pt, height: 150pt, margin: 10pt, bleed: (top: 24pt, left: 16pt))
First paragraph.
";
    let text = compile_synctex(&[("main.typ", SOURCE)]);
    let (width, height) = (sp(150.0 + 16.0), sp(150.0 + 24.0));
    assert!(
        text.contains(&format!("\n[1,2:0,{height}:{width},{height},0\n")),
        "page box with bleed: {text}"
    );

    let hboxes = hboxes_by_page(&text).remove(0);
    let [hbox] = &hboxes[..] else {
        panic!("one record: {hboxes:?}");
    };
    assert_eq!(hbox.x, sp(16.0 + 10.0), "{hbox:?}");
    assert!(hbox.y > sp(24.0 + 10.0), "{hbox:?}");
}

#[test]
fn test_compile_synctex_only_for_correct_output() {
    let root = GIT_ROOT.join("target/e2e/tinymist-cli");
    tinymist_std::fs::paths::temp_dir_in(root, |tmp| {
        let tmp = tmp.clean();
        let input = tmp.join("main.typ");
        std::fs::write(&input, "Hello\n").expect("should write the source");

        let synctex_of = |name: &str| tmp.join(name).with_extension("synctex.gz");
        let compile = |args: &[&str], name: &str| {
            let status = cli()
                .arg("compile")
                .args(args)
                .arg(&input)
                .arg(tmp.join(name))
                .status();
            status.expect("should run").success()
        };

        assert!(compile(&[], "plain.pdf"));
        assert!(
            !synctex_of("plain.pdf").exists(),
            "no file without the flag"
        );

        // Neither output can have a correct SyncTeX file, so they must not
        // silently go without one or get a wrong one.
        assert!(!compile(&["--synctex"], "image.png"));
        assert!(!synctex_of("image.png").exists());
        assert!(!compile(&["--synctex", "--pages", "1"], "subset.pdf"));
        assert!(!synctex_of("subset.pdf").exists());

        std::fs::write(&input, "#panic()\n").expect("should write the source");
        assert!(!compile(&["--synctex"], "broken.pdf"));
        assert!(
            !synctex_of("broken.pdf").exists(),
            "no file for a failed compilation"
        );

        Ok(())
    })
    .expect("test should succeed");
}

#[test]
fn test_compile_synctex_failure_keeps_pdf() {
    let root = GIT_ROOT.join("target/e2e/tinymist-cli");
    tinymist_std::fs::paths::temp_dir_in(root, |tmp| {
        let tmp = tmp.clean();
        let (input, out) = (tmp.join("main.typ"), tmp.join("main.pdf"));
        let synctex = out.with_extension("synctex.gz");
        let compile = || {
            let status = cli()
                .arg("compile")
                .arg("--synctex")
                .arg(&input)
                .arg(&out)
                .status();
            status.expect("should run").success()
        };

        std::fs::write(&input, "Old\n").expect("should write the source");
        assert!(compile());
        let old = std::fs::read(&out).expect("pdf should exist");

        // A directory in the way of the SyncTeX file makes the export fail,
        // and the PDF must not get ahead of its SyncTeX file.
        std::fs::write(&input, "New\n").expect("should write the source");
        std::fs::remove_file(&synctex).expect("should remove the synctex file");
        std::fs::create_dir(&synctex).expect("should create the directory");
        assert!(!compile());
        let new = std::fs::read(&out).expect("pdf should exist");
        assert!(new == old, "the old pdf should be kept");

        Ok(())
    })
    .expect("test should succeed");
}

#[test]
fn test_generate_script_keeps_synctex() {
    let root = GIT_ROOT.join("target/e2e/tinymist-cli");
    tinymist_std::fs::paths::temp_dir_in(root, |tmp| {
        let tmp = tmp.clean();
        std::fs::write(tmp.join("main.typ"), "Hello\n").expect("should write the source");

        let run = |args: &[&str]| cli().current_dir(&tmp).args(args).status();
        let compile = run(&["compile", "--save-lock", "--synctex", "main.typ"]);
        assert!(compile.expect("should run").success());
        assert!(run(&["generate-script", "bash"])
            .expect("should run")
            .success());

        let script = std::fs::read_to_string(tmp.join("build.sh")).expect("script should exist");
        assert!(
            script.contains("--synctex"),
            "script should keep the flag: {script}"
        );

        Ok(())
    })
    .expect("test should succeed");
}

#[test]
fn test_compile_synctex() {
    const INPUT_REL: &str = "tests/workspaces/book/main.typ";

    let cwd = GIT_ROOT.clone();
    let root = cwd.join("target/e2e/tinymist-cli");

    std::env::set_current_dir(&cwd).expect("should change current directory");
    tinymist_std::fs::paths::temp_dir_in(root, |tmp| {
        let out = tmp.clean().join("book.pdf");

        insta_cmd::assert_cmd_snapshot!(cli().arg("compile").arg("--synctex").arg(INPUT_REL).arg(&out), @"
        success: true
        exit_code: 0
        ----- stdout -----

        ----- stderr -----
        ");
        assert!(out.exists(), "pdf should exist: {out:?}");

        let text = read_synctex(&out.with_extension("synctex.gz"));

        // The header names every file that contributed text, with absolute
        // paths; main.typ only includes the chapters and has no text of its own.
        let header = text
            .lines()
            .take_while(|line| !line.starts_with("Content:"))
            .collect::<Vec<_>>()
            .join("\n")
            .replace(&*cwd.to_string_lossy(), "<root>")
            .replace('\\', "/");
        insta::assert_snapshot!(header, @"
        SyncTeX Version:1
        Input:1:<root>/tests/workspaces/book/chapters/chapter1.typ
        Input:2:<root>/tests/workspaces/book/chapters/chapter2.typ
        Output:pdf
        Magnification:1000
        Unit:1
        X Offset:0
        Y Offset:0
        ");

        // One page block with a page box and one hbox per text run; the
        // heading of chapter 1 is on line 2 of its file, the lorem text on
        // line 4.
        assert!(text.contains("\n{1\n[1,2:"), "page 1 should start with the page box");
        assert!(text.contains("\n}1\n"), "page 1 should be closed");
        let hboxes = text.lines().filter(|line| line.starts_with('(')).collect::<Vec<_>>();
        assert!(hboxes.len() >= 4, "expected text runs for two headings and two paragraphs, got {hboxes:?}");
        assert!(hboxes.iter().any(|line| line.starts_with("(1,2:")), "heading of chapter 1 on line 2");
        assert!(hboxes.iter().any(|line| line.starts_with("(1,4:")), "text of chapter 1 on line 4");
        assert!(hboxes.iter().any(|line| line.starts_with("(2,2:")), "heading of chapter 2 on line 2");
        assert!(text.contains("\nPostamble:\nCount:"), "postamble should carry a record count");

        Ok(())
    })
    .expect("test should succeed");
}
