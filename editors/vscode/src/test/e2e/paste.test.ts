// You can import and use all API from the 'vscode' module
// as well as import your extension to test it

import { mock } from "node:test";
import * as vscode from "vscode";
import * as path from "path";
import { CancellationToken } from "vscode-languageclient";
import { DropProvider, getDesiredNewFilePath } from "../../features/drop-paste";
import { tinymist } from "../../lsp";
import type { Context } from ".";

export async function getTests(ctx: Context) {
  const workspaceCtx = ctx.workspaceCtx("book");
  const baseUri = workspaceCtx.workspaceUri();

  const prepareMain = async (mainPath: string) => {
    const uri = workspaceCtx.workspaceUri();
    const mainUrl = vscode.Uri.joinPath(uri, mainPath);

    console.log("Start file test on ", mainUrl.fsPath);
    const editor = await workspaceCtx.openDocument(mainUrl);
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
    const { document } = await prepareMain("main.typ");
    const drop = async (mime: string, item: vscode.DataTransferItem) => {
      const data = new vscode.DataTransfer();
      data.set(mime, item);
      const edits = await new DropProvider().provideDocumentDropEdits(
        document,
        document.positionAt(document.getText().length),
        data,
        CancellationToken.None,
      );
      return edits?.[0];
    };

    suite.addTest("drop a mixed-case PDF as an image without renaming it", async () => {
      const pdf = vscode.Uri.joinPath(baseUri, "Figure.PdF");
      const edit = await drop("text/uri-list", new vscode.DataTransferItem(pdf.toString()));
      ctx
        .expect(edit?.additionalEdit?.get(document.uri)[0].newText)
        .to.equal('#image("Figure.PdF")');
    });

    suite.addTest("ignore SVG markup without a file", async () => {
      const markup = new vscode.DataTransferItem("<svg/>");
      ctx.expect(await drop("image/svg+xml", markup)).to.equal(undefined);
    });

    suite.addTest("copy an external SVG into assets and insert its reference", async () => {
      const file = {
        name: "Logo.SVG",
        uri: vscode.Uri.joinPath(baseUri, "..", "Logo.SVG"),
        data: async () => Buffer.from("<svg/>"),
      };
      const item = new vscode.DataTransferItem(undefined);
      item.asFile = () => file;

      // Route the test bundle's client through the active extension.
      const run = (cmd: string, args: unknown[]) => vscode.commands.executeCommand(cmd, ...args);
      const command = mock.method(tinymist, "executeCommand", run);
      const create = mock.method(vscode.WorkspaceEdit.prototype, "createFile");
      try {
        const edit = (await drop("image/svg+xml", item))?.additionalEdit;
        ctx.expect(edit?.get(document.uri)[0].newText).to.equal('#image("assets/Logo.SVG")');

        const copies = create.mock.calls.filter((call) => call.this === edit);
        ctx.expect(copies).to.have.length(1);
        const [uri, options] = copies[0].arguments;
        ctx.expect(uri.fsPath).to.equal(path.join(baseUri.fsPath, "assets", file.name));
        ctx.expect(options?.contents).to.equal(file);
      } finally {
        create.mock.restore();
        command.mock.restore();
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
