export function setupDrag() {
  let lastPos = { x: 0, y: 0 };
  let moved = false;
  let containerElement: HTMLElement | null = null;
  let scrollElement: HTMLElement | null = null;
  let dragOverlay: HTMLDivElement | null = null;

  // Use a sibling fixed overlay instead of toggling `cursor` on `#typst-container`:
  // `cursor` is inherited, so changing it on the SVG ancestor forces style
  // recalculation across the entire document tree (#2807).
  const showDragOverlay = () => {
    if (dragOverlay) return;
    const overlay = document.createElement("div");
    overlay.style.position = "fixed";
    overlay.style.inset = "0";
    overlay.style.zIndex = "2147483647";
    overlay.style.cursor = "grabbing";
    document.body.appendChild(overlay);
    dragOverlay = overlay;
  };
  const hideDragOverlay = () => {
    if (!dragOverlay) return;
    dragOverlay.remove();
    dragOverlay = null;
  };

  const mouseMoveHandler = function (e: MouseEvent) {
    // How far the mouse has been moved
    const dx = e.clientX - lastPos.x;
    const dy = e.clientY - lastPos.y;

    if (!moved && (dx !== 0 || dy !== 0)) {
      showDragOverlay();
      moved = true;
    }

    scrollElement!.scrollBy(-dx, -dy);
    lastPos = {
      x: e.clientX,
      y: e.clientY,
    };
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
    hideDragOverlay();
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
