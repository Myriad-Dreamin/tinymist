import { expect, test, vi } from "vitest";
import type { ExtensionContext, TextDocument, TextEditor } from "vscode";
import { IContext } from "./context";

const window = vi.hoisted(() => ({
  activeTextEditor: undefined as TextEditor | undefined,
  visibleTextEditors: [] as TextEditor[],
  onDidChangeActiveTextEditor: vi.fn((_listener: (editor?: TextEditor) => void) => ({
    dispose() {},
  })),
}));

vi.mock("vscode", () => ({ window, ViewColumn: {} }));

test("preview jumps prefer the last focused visible editor of the target document", () => {
  const document = { languageId: "typst", uri: { scheme: "file" } } as TextDocument;
  const first = { document, viewColumn: 1 } as TextEditor;
  const second = { document, viewColumn: 2 } as TextEditor;
  window.visibleTextEditors = [first, second];
  window.activeTextEditor = second;
  new IContext({ subscriptions: [] } as unknown as ExtensionContext);
  expect(IContext.previewColumn(document)).toBe(2);

  const [focus] = window.onDidChangeActiveTextEditor.mock.calls[0];
  focus(first);
  focus(undefined);
  expect(IContext.currentActiveEditor()).toBeUndefined();
  expect(IContext.previewColumn(document)).toBe(1);
  expect(IContext.previewColumn({ ...document })).toBeUndefined();

  // A moved editor keeps its identity. A reopened tab in that column does not.
  Object.assign(first, { viewColumn: 3 });
  expect(IContext.previewColumn(document)).toBe(3);
  window.visibleTextEditors = [{ ...first }, second];
  expect(IContext.previewColumn(document)).toBeUndefined();

  window.visibleTextEditors = [second];
  expect(IContext.previewColumn(document)).toBeUndefined();
  focus(second);
  focus(undefined);
  Object.assign(document, { isClosed: true });
  expect(IContext.previewColumn(document)).toBeUndefined();
});
