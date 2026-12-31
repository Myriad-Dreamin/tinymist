import { afterEach, expect, it, vi } from "vitest";
import { setupDrag } from "./drag";

afterEach(() => {
  vi.unstubAllGlobals();
});

it.each(["mouseup", "blur", "missed mouseup"])(
  "keeps the document cursor stable through a drag and %s",
  (end) => {
    const classes = new Set<string>();
    const container = Object.assign(new EventTarget(), {
      style: { cursor: "" },
      closest: () => null,
      classList: {
        contains: (name: string) => classes.has(name),
        add: (name: string) => classes.add(name),
        remove: (name: string) => classes.delete(name),
      },
    });
    const scroller = { scrollBy: vi.fn() };
    vi.stubGlobal("window", new EventTarget());
    vi.stubGlobal(
      "document",
      Object.assign(new EventTarget(), {
        getElementById: (id: string) => (id === "typst-container" ? container : scroller),
      }),
    );
    setupDrag();
    document.dispatchEvent(new Event("DOMContentLoaded"));

    container.dispatchEvent(Object.assign(new Event("mousedown"), { clientX: 9, clientY: 15 }));
    expect(container.style.cursor).toBe("");
    const move = (clientX: number, clientY: number, buttons = 1) =>
      document.dispatchEvent(Object.assign(new Event("mousemove"), { clientX, clientY, buttons }));
    move(9, 15);
    expect(classes.has("dragging")).toBe(false);
    move(5, 4);
    expect(scroller.scrollBy).toHaveBeenCalledWith(4, 11);
    expect(container.style.cursor).toBe("");
    expect(classes.has("dragging")).toBe(true);

    if (end === "missed mouseup") {
      move(7, 7, 0);
    } else {
      (end === "blur" ? window : document).dispatchEvent(new Event(end));
    }
    expect(classes.has("dragging")).toBe(false);
    expect(container.style.cursor).toBe("");
    move(1, 1);
    expect(scroller.scrollBy).toHaveBeenCalledTimes(1);
  },
);
