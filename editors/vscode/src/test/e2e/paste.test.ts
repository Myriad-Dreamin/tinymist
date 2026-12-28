// You can import and use all API from the 'vscode' module
// as well as import your extension to test it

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
    await ctx.activateTinymist();
    return editor;
  };

  const tit = (name: string) => async (uri: vscode.Uri, script: string, toBe: string) => {
    const res = await getDesiredNewFilePath(uri, script, { name }, async (uri, code) =>
      vscode.commands.executeCommand("tinymist.interactCodeContext", {
        textDocument: { uri: uri.toString() },
        query: [{ kind: "pathAt", code, inputs: {} }],
      }),
    );
    const x = path.resolve(res.fsPath);
    const expected = path.resolve(baseUri.fsPath, toBe);
    ctx.expect(x).to.be.eq(expected, `scriptRes=${x}, expected=${expected}`);
  };
  const pngTest = tit("test.png");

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

    const paste = async (transfer: vscode.DataTransfer) => {
      const source = new vscode.CancellationTokenSource();
      try {
        return await new PasteResourceProvider().provideDocumentPasteEdits(
          editor.document,
          [new vscode.Range(0, 0, 0, 0)],
          transfer,
          { triggerKind: vscode.DocumentPasteTriggerKind.Automatic, only: undefined },
          source.token,
        );
      } finally {
        source.dispose();
      }
    };

    suite.addTest("ignore SVG clipboard markup", async () => {
      const transfer = new vscode.DataTransfer();
      transfer.set("image/svg+xml", new vscode.DataTransferItem("<svg/>"));
      ctx.expect(await paste(transfer)).to.equal(undefined);
    });
    suite.addTest("paste local SVG file", async () => {
      const uri = vscode.Uri.joinPath(baseUri, "assets", "Logo.SVG");
      const file: vscode.DataTransferFile = {
        name: "Logo.SVG",
        uri,
        data: async () => new Uint8Array(),
      };
      const item = new vscode.DataTransferItem(undefined);
      item.asFile = () => file;
      const transfer = new vscode.DataTransfer();
      transfer.set("image/svg+xml", item);

      const edits = await paste(transfer);
      ctx.expect(edits).to.have.lengthOf(1);
      // The reference is inserted by `additionalEdit`; `insertText` stays empty.
      const text = edits![0].additionalEdit?.get(editor.document.uri)[0]?.newText;
      ctx.expect(text).to.include('image("assets/Logo.SVG")');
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
