import { expect, test, vi } from "vitest";
import type { ExtensionContext, TextDocument, TextEditor } from "vscode";
import type { BaseLanguageClient } from "vscode-languageclient";
import { IContext } from "./context";
import { tinymist } from "./lsp";

const { window, workspace, TabInputText, focus } = vi.hoisted(() => {
  class TabInputText {
    constructor(public uri: TextDocument["uri"]) {}
  }

  const listeners = new Set<(editor?: TextEditor) => void>();
  const window = {
    activeTextEditor: undefined as TextEditor | undefined,
    visibleTextEditors: [] as TextEditor[],
    tabGroups: { all: [] as { viewColumn: number; tabs: { input: TabInputText }[] }[] },
    createOutputChannel: vi.fn(),
    showTextDocument: vi.fn(),
    onDidChangeActiveTextEditor(listener: (editor?: TextEditor) => void) {
      listeners.add(listener);
      return { dispose: () => listeners.delete(listener) };
    },
  };

  function focus(editor?: TextEditor) {
    window.activeTextEditor = editor;
    for (const listener of listeners) listener(editor);
  }

  return { window, workspace: { textDocuments: [] as TextDocument[] }, TabInputText, focus };
});

vi.mock("vscode", () => ({
  window,
  workspace,
  TabInputText,
  ViewColumn: {},
  Position: class {},
  Range: class {
    constructor(
      public start: unknown,
      public end: unknown,
    ) {}
  },
  Selection: class {},
  TextEditorRevealType: { InCenter: 0 },
}));
vi.mock("vscode-languageclient", () => ({ RequestType: class {} }));
vi.mock("vscode-languageclient/lib/common/utils/is", () => ({}));
vi.mock("./features/preview", () => ({}));

test("preview clicks open the last focused source group while it is visible", async () => {
  const filepath = "/main.typ";
  const uri = { scheme: "file", fsPath: filepath };
  const document = { languageId: "typst", uri } as TextDocument;
  const first = { document, viewColumn: 1, revealRange: vi.fn() } as unknown as TextEditor;
  const second = { ...first, viewColumn: 2 };
  workspace.textDocuments = [document];
  window.visibleTextEditors = [first, second];
  window.tabGroups.all = [1, 2].map((viewColumn) => ({
    viewColumn,
    tabs: [{ input: new TabInputText(document.uri) }],
  }));
  window.showTextDocument.mockImplementation((_doc, column) => (column === 2 ? second : first));

  new IContext({ subscriptions: [] } as unknown as ExtensionContext);
  const jump = { filepath, start: [0, 0], end: [0, 1] };
  type Handler = (params: typeof jump) => Promise<void>;
  const handlers = new Map<string, Handler>();
  const client = {
    onNotification(method: string, handler: Handler) {
      handlers.set(method, handler);
    },
  };
  tinymist.registerPreviewNotifications(client as unknown as BaseLanguageClient);
  const scrollSource = handlers.get("tinymist/preview/scrollSource")!;

  focus(second);
  focus(undefined); // The preview takes focus.
  await scrollSource(jump);
  expect(window.showTextDocument).toHaveBeenCalledTimes(1);
  expect(window.showTextDocument).toHaveBeenCalledWith(document, 2);

  window.showTextDocument.mockClear();
  window.visibleTextEditors = [first];
  window.tabGroups.all.pop();
  await scrollSource(jump);
  expect(window.showTextDocument).toHaveBeenCalledTimes(1);
  expect(window.showTextDocument).toHaveBeenCalledWith(document, 1);
});
