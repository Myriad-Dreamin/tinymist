import * as assert from "node:assert/strict";
import { mock } from "node:test";
import * as vscode from "vscode";
import * as path from "path";
import { CancellationToken } from "vscode-languageclient";
import {
  DropProvider,
  getDesiredNewFilePath,
  PasteResourceProvider,
} from "../../features/drop-paste";
import type { Context } from ".";

export async function getTests(ctx: Context) {
  const workspaceCtx = ctx.workspaceCtx("book");
  const baseUri = workspaceCtx.workspaceUri();

  const prepareMain = async (mainPath: string) => {
    const editor = await workspaceCtx.openDocument(vscode.Uri.joinPath(baseUri, mainPath));
    const extension = vscode.extensions.getExtension("myriad-dreamin.tinymist");
    assert.ok(extension, "Tinymist extension is unavailable");
    await extension.activate();
    return editor;
  };

  const pngTest = async (uri: vscode.Uri, script: string, toBe: string) => {
    const res = await getDesiredNewFilePath(uri, script, { name: "test.png" });
    const x = path.resolve(res.fsPath);
    const expected = path.resolve(baseUri.fsPath, toBe);
    ctx.expect(x).to.be.eq(expected, `scriptRes=${x}, expected=${expected}`);
  };

  await workspaceCtx.suite("getDesiredNewFilePath", async (suite) => {
    const editor = await prepareMain("main.typ");
    suite.addTest("assets", () => pngTest(editor.document.uri, "$root/assets", "assets/test.png"));
    suite.addTest("assets name", () =>
      pngTest(editor.document.uri, "$root/assets/$name", "assets/main/test.png"),
    );
    suite.addTest("assets dir name", () =>
      pngTest(editor.document.uri, "$root/assets/$dir/$name", "assets/main/test.png"),
    );
  });
  await workspaceCtx.suite("drop and paste", async (suite) => {
    const editor = await prepareMain("main.typ");
    suite.addTest("drop a mixed-case PDF as an image without renaming it", async () => {
      const { document } = editor;
      const pdf = vscode.Uri.joinPath(baseUri, "Figure.PdF");
      const file = new vscode.DataTransferItem(undefined);
      file.asFile = () => ({ name: "Figure.PdF", uri: pdf, data: async () => new Uint8Array() });
      for (const [mime, item] of [
        ["text/uri-list", new vscode.DataTransferItem(pdf.toString())],
        ["application/pdf", file],
      ] as const) {
        const data = new vscode.DataTransfer();
        data.set(mime, item);
        const edits = await new DropProvider().provideDocumentDropEdits(
          document,
          document.positionAt(document.getText().length),
          data,
          CancellationToken.None,
        );
        ctx
          .expect(edits?.[0].additionalEdit?.get(document.uri)[0].newText, mime)
          .to.equal('#image("Figure.PdF")');
      }
    });

    const paste = (item: vscode.DataTransferItem) => {
      const transfer = new vscode.DataTransfer();
      transfer.set("image/svg+xml", item);
      return new PasteResourceProvider().provideDocumentPasteEdits(
        editor.document,
        [new vscode.Range(0, 0, 0, 0)],
        transfer,
        { triggerKind: vscode.DocumentPasteTriggerKind.Automatic, only: undefined },
        CancellationToken.None,
      );
    };

    suite.addTest("ignore SVG clipboard markup", async () => {
      assert.equal(await paste(new vscode.DataTransferItem("<svg/>")), undefined);
    });

    suite.addTest("copy an external SVG into assets and insert its reference", async () => {
      const file: vscode.DataTransferFile = {
        name: "Logo.SVG",
        uri: vscode.Uri.joinPath(baseUri, "..", "Logo.SVG"),
        data: async () => Buffer.from("<svg/>"),
      };
      const item = new vscode.DataTransferItem(undefined);
      item.asFile = () => file;

      // Only VS Code can materialize a live clipboard file; check the edit we hand it.
      const create = mock.method(vscode.WorkspaceEdit.prototype, "createFile");
      try {
        const edit = (await paste(item))?.[0].additionalEdit;
        assert.ok(edit);
        assert.equal(edit.get(editor.document.uri)[0].newText, '#image("assets/Logo.SVG")');
        const copies = create.mock.calls.filter((call) => call.this === edit);
        assert.equal(copies.length, 1);
        const [copy] = copies;
        assert.equal(copy.arguments[0].fsPath, path.join(baseUri.fsPath, "assets", file.name));
        assert.equal(copy.arguments[1]?.contents, file);
      } finally {
        create.mock.restore();
      }
    });
  });
  await workspaceCtx.suite("getDesiredNewFilePathInSubFile", async (suite) => {
    const editor = await prepareMain("chapters/chapter1.typ");
    suite.addTest("assets", () => pngTest(editor.document.uri, "$root/assets", "assets/test.png"));
    suite.addTest("assets name", () =>
      pngTest(editor.document.uri, "$root/assets/$name", "assets/chapter1/test.png"),
    );
    suite.addTest("assets dir name", () =>
      pngTest(editor.document.uri, "$root/assets/$dir/$name", "assets/chapters/chapter1/test.png"),
    );
  });
}
