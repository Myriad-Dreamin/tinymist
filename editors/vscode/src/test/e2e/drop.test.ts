import * as vscode from "vscode";
import { DropProvider } from "../../features/drop-paste";
import type { Context } from ".";

export async function getTests(ctx: Context) {
  const workspaceCtx = ctx.workspaceCtx("book");
  await workspaceCtx.suite("DropProvider", async (suite) => {
    for (const filename of ["figure.pdf", "Figure.PDF", "Figure.PdF"]) {
      suite.addTest(`insert dropped ${filename} as an image in markup`, async () => {
        const baseUri = workspaceCtx.workspaceUri();
        const { document } = await workspaceCtx.openDocument(
          vscode.Uri.joinPath(baseUri, "main.typ"),
        );
        await ctx.activateTinymist();

        const position = document.positionAt(document.getText().length);
        const pdf = vscode.Uri.joinPath(baseUri, filename);
        const data = new vscode.DataTransfer();
        data.set("text/uri-list", new vscode.DataTransferItem(pdf.toString()));

        const source = new vscode.CancellationTokenSource();
        try {
          const edits = await new DropProvider().provideDocumentDropEdits(
            document,
            position,
            data,
            source.token,
          );
          const changes = edits?.[0]?.additionalEdit?.get(document.uri);
          ctx.expect(changes?.map((edit) => edit.newText)).to.deep.equal([`#image("${filename}")`]);
        } finally {
          source.dispose();
        }
      });
    }
  });
}
