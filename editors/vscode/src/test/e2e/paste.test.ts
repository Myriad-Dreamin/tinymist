// You can import and use all API from the 'vscode' module
// as well as import your extension to test it

import * as vscode from "vscode";
import * as path from "path";
import { getDesiredNewFilePath, PasteResourceProvider } from "../../features/drop-paste";
import type { Context } from ".";

export async function getTests(ctx: Context) {
  const workspaceCtx = ctx.workspaceCtx("book");
  const baseUri = workspaceCtx.workspaceUri();

  const prepareMain = async (mainPath: string) => {
    const uri = workspaceCtx.workspaceUri();
    const mainUrl = vscode.Uri.joinPath(uri, mainPath);

    console.log("Start file test on ", mainUrl.fsPath);
    return await workspaceCtx.openDocument(mainUrl);
  };

  const testDesiredNewFilePath = async (
    uri: vscode.Uri,
    pasteScript: string,
    file: Pick<vscode.DataTransferFile, "name">,
  ) => {
    for (;;) {
      let commandNotFound = false;
      const res = await getDesiredNewFilePath(uri, pasteScript, file, async (uri, code) => {
        try {
          return await vscode.commands.executeCommand<any>("tinymist.interactCodeContext", {
            textDocument: { uri: uri.toString() },
            query: [
              {
                kind: "pathAt",
                code,
                inputs: {},
              },
            ],
          });
        } catch (err: any) {
          if (err.toString().includes("not found")) {
            commandNotFound = true;
          }
          throw err;
        }
      });
      if (commandNotFound) {
        console.log("probing interactCodeContext command");
        await new Promise((resolve) => setTimeout(resolve, 500));
        continue;
      }

      ctx.expect(res).to.be.ok;
      return res;
    }
  };

  const tit = (name: string) => async (uri: vscode.Uri, script: string, toBe: string) => {
    const res = await testDesiredNewFilePath(uri, script, { name });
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
  await workspaceCtx.suite("pasteResource", async (suite) => {
    const editor = await prepareMain("main.typ");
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
