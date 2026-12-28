import * as assert from "node:assert/strict";
import * as vscode from "vscode";
import type { BaseLanguageClient } from "vscode-languageclient";
import { IContext } from "../../context";
import { tinymist } from "../../lsp";
import type { Context } from ".";

export async function getTests(ctx: Context) {
  await ctx.workspaceCtx("book").suite("preview", async (suite) => {
    suite.addTest("jump back to the last visible source pane", async () => {
      const handlers = new Map<string, (jump: unknown) => Promise<void>>();
      tinymist.registerPreviewNotifications({
        onNotification: handlers.set.bind(handlers),
      } as unknown as BaseLanguageClient);
      const scroll = handlers.get("tinymist/preview/scrollSource")!;
      const subscriptions: vscode.Disposable[] = [];
      new IContext({ subscriptions } as vscode.ExtensionContext);
      const uri = vscode.Uri.joinPath(ctx.workspaceUri(), "main.typ");
      const jumpFrom = async (column: vscode.ViewColumn) => {
        const focused = new Promise<vscode.TextEditor | undefined>((resolve) => {
          vscode.window.onDidChangeActiveTextEditor(resolve, undefined, subscriptions);
        });
        subscriptions.push(vscode.window.createWebviewPanel("test", "Preview", column));
        assert.equal(await focused, undefined);
        await scroll({ filepath: uri.fsPath, start: [0, 0], end: [0, 1] });
        return vscode.window.activeTextEditor?.viewColumn;
      };
      try {
        const doc = await vscode.workspace.openTextDocument(uri);
        await vscode.window.showTextDocument(doc, vscode.ViewColumn.One);
        await vscode.window.showTextDocument(doc, {
          viewColumn: vscode.ViewColumn.Two,
          preview: false,
        });
        assert.equal(await jumpFrom(vscode.ViewColumn.Three), vscode.ViewColumn.Two);
        assert.equal(await jumpFrom(vscode.ViewColumn.Two), vscode.ViewColumn.One);
      } finally {
        vscode.Disposable.from(...subscriptions).dispose();
        await vscode.commands.executeCommand("workbench.action.joinAllGroups");
      }
    });
  });
}
