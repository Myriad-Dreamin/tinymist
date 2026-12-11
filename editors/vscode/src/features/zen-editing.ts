import * as vscode from "vscode";

import { IContext } from "../context";
import { isTypstDocument } from "../util";

/**
 * Registers the Typst-scoped Zen Editing command.
 *
 * This first step delegates the layout transition to VS Code's native Zen Mode.
 * It deliberately leaves the Typst source document untouched.
 */
export function zenEditingActivate(context: IContext): void {
  context.subscriptions.push(
    vscode.commands.registerCommand("tinymist.toggleZenEditing", async () => {
      const editor = vscode.window.activeTextEditor;
      if (!isTypstDocument(editor?.document)) {
        await vscode.window.showWarningMessage(
          "Open a Typst document before toggling Zen Editing.",
        );
        return;
      }

      await vscode.commands.executeCommand("workbench.action.toggleZenMode");
    }),
  );
}
