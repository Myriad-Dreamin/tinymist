export function setupDrag() {
  let lastPos = { x: 0, y: 0 };
  let moved = false;
  let containerElement: HTMLElement | null = null;
  let scrollElement: HTMLElement | null = null;
  const mouseMoveHandler = function (e: MouseEvent) {
    // The mouse may have been released outside the webview.
    if (!e.buttons) return mouseUpHandler();

    // How far the mouse has been moved
    const dx = e.clientX - lastPos.x;
    const dy = e.clientY - lastPos.y;

    if (!dx && !dy) return;

    // Wait for movement so a click still reaches the original page element.
    if (!moved) containerElement!.classList.add("dragging");
    scrollElement!.scrollBy(-dx, -dy);
    lastPos = {
      x: e.clientX,
      y: e.clientY,
    };
    moved = true;
  };
  const goodDrag = (element: HTMLElement | null): element is HTMLElement => {
    if (!element) return false;
    // is not child of id=typst-container-top
    while (element) {
      if (element.id === "typst-container-top") {
        return false;
      }
      element = element.parentElement;
    }
    return true;
  };
  const mouseUpHandler = function () {
    document.removeEventListener("mousemove", mouseMoveHandler);
    document.removeEventListener("mouseup", mouseUpHandler);
    window.removeEventListener("blur", mouseUpHandler);
    containerElement?.classList.remove("dragging");
    if (!goodDrag(containerElement)) return;
    if (!moved) {
      document.getSelection()?.removeAllRanges();
    }
  };
  const mouseDownHandler = function (e: MouseEvent) {
    lastPos = {
      // Get the current mouse position
      x: e.clientX,
      y: e.clientY,
    };
    if (!goodDrag(containerElement)) return;
    const elementUnderMouse = e.target as HTMLElement | null;
    if (elementUnderMouse !== null && elementUnderMouse.classList.contains("tsel")) {
      return;
    }
    // Do not start a drag on a link: preventing this mousedown would also keep the
    // click from focusing the preview, and VS Code ignores link clicks coming from a
    // webview that does not have focus.
    if (elementUnderMouse?.closest("a")) {
      return;
    }
    e.preventDefault();
    moved = false;

    document.addEventListener("mousemove", mouseMoveHandler);
    document.addEventListener("mouseup", mouseUpHandler);
    window.addEventListener("blur", mouseUpHandler);
  };
  document.addEventListener("DOMContentLoaded", () => {
    containerElement = document.getElementById("typst-container");
    scrollElement = document.getElementById("typst-container-main");
    if (!containerElement || !scrollElement) return;
    containerElement.addEventListener("mousedown", mouseDownHandler);
  });
}
