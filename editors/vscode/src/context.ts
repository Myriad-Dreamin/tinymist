import * as vscode from "vscode";
import { isTypstDocument } from "./util";

/**
 * The active editor owning *typst language document* to track.
 */
let activeEditor: vscode.TextEditor | undefined;

// Remember only the last focused editor without keeping a closed editor alive.
let lastFocused = new WeakSet<vscode.TextEditor>();

export class IContext {
  subscriptions: vscode.Disposable[];

  fileLevelCodelens: ICommand[];

  constructor(public context: vscode.ExtensionContext) {
    this.subscriptions = context.subscriptions;
    this.fileLevelCodelens = [];
    const initial = vscode.window.activeTextEditor;
    lastFocused = new WeakSet(initial ? [initial] : []);

    // Tracks the active editor owning *typst language document*.
    context.subscriptions.push(
      vscode.window.onDidChangeActiveTextEditor((editor: vscode.TextEditor | undefined) => {
        // A preview webview can take focus without activating another text editor.
        if (editor) lastFocused = new WeakSet([editor]);
        if (isTypstDocument(editor?.document)) {
          activeEditor = editor;
        } else if (editor === undefined || activeEditor?.document.isClosed) {
          activeEditor = undefined;
        }
      }),
    );
  }

  static previewColumn(document: vscode.TextDocument): vscode.ViewColumn | undefined {
    if (document.isClosed) return undefined;
    return vscode.window.visibleTextEditors.find(
      (editor) => lastFocused.has(editor) && editor.document === document,
    )?.viewColumn;
  }

  // todo: remove me
  static currentActiveEditor(): vscode.TextEditor | undefined {
    return activeEditor;
  }

  currentActiveEditor(): vscode.TextEditor | undefined {
    return IContext.currentActiveEditor();
  }

  registerFileLevelCommand(command: IFileLevelCommand) {
    this.fileLevelCodelens.push(command);
    this.subscriptions.push(
      vscode.commands.registerCommand(command.command, (...args: unknown[]) =>
        command.execute(this.provideEditor({}), ...args),
      ),
    );
  }

  provideEditor(context: FileLevelContext): FileLevelContext {
    context.currentEditor = activeEditor || vscode.window.activeTextEditor;

    return context;
  }

  getCwd(context: any) {
    if (context.cwd) {
      return context.cwd;
    }

    return this.getRootForUri(context.currentEditor?.document?.uri as vscode.Uri);
  }

  getRootForUri(uri?: vscode.Uri) {
    const enclosedRoot = uri && vscode.workspace.getWorkspaceFolder(uri);
    if (enclosedRoot) {
      return enclosedRoot.uri.fsPath;
    }

    if (uri) {
      return vscode.Uri.joinPath(uri, "..").fsPath;
    }

    return undefined;
  }

  isValidEditor(currentEditor: vscode.TextEditor | undefined): currentEditor is vscode.TextEditor {
    if (!currentEditor) {
      vscode.window.showWarningMessage("No editor found for command.");
      return false;
    }

    return true;
  }

  // todo: provide it correctly.
  tinymistExecutable?: string;
  tinymistExec?: ICommand<ExecContext, Promise<ExecResult | undefined>>;

  showErrorMessage(message: string) {
    vscode.window.showErrorMessage(message);
  }
}

export interface FileLevelContext {
  currentEditor?: vscode.TextEditor;
}

export interface ICommand<T = unknown, R = any> {
  command: string;
  execute(context: T, ...args: unknown[]): R;
}

export type IFileLevelCommand = ICommand<FileLevelContext>;

export interface ExecContext extends FileLevelContext {
  cwd?: string;
  isTTY?: boolean;
  stdout?: (data: Buffer) => void;
  stderr?: (data: Buffer) => void;
  killer?: vscode.EventEmitter<void>;
}

export interface ExecResult {
  stdout: Buffer;
  stderr: Buffer;
  code: number;
  signal?: any;
}
