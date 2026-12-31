import type { RenderSession } from "@myriaddreamin/typst.ts/dist/esm/renderer.mjs";
import { htmlExcerpt, renderPageRegion, type PageTarget } from "./link-region";
import styles from "./styles/link-popup.css?inline";

export interface LinkPreview {
  destination: PageTarget | Element;
  title: string;
}

const margin = 12;
const headerHeight = 32;

export function installLinkPopup(root: HTMLElement, session?: RenderSession) {
  const previews = new WeakMap<Element, LinkPreview>();
  const listeners = new AbortController();
  const { signal } = listeners;
  let active: Element | undefined;
  let popup: HTMLElement | undefined;
  let timer: number | undefined;

  function dismiss() {
    window.clearTimeout(timer);
    active = undefined;
    popup?.remove();
    popup = undefined;
  }

  async function show(anchor: Element, { destination, title }: LinkPreview) {
    const rect = anchor.getBoundingClientRect();
    const below = window.innerHeight - rect.bottom;
    const above = rect.top;
    const width = Math.min(600, window.innerWidth - 2 * margin);
    const height = Math.min(460, Math.max(below, above) - 2 * margin - headerHeight);
    if (width <= 0 || height <= 0) {
      return;
    }

    const host = document.createElement("div");
    popup = host;
    host.className = "typst-link-popup";
    host.inert = true;
    host.style.maxWidth = `${width}px`;
    host.style.maxHeight = `${height + headerHeight}px`;
    if (below >= height + headerHeight + 2 * margin) {
      host.style.top = `${rect.bottom + margin}px`;
    } else {
      host.style.bottom = `${window.innerHeight - rect.top + margin}px`;
    }
    // The HTML preview replaces the entire document, including the viewer CSS.
    const shadow = host.attachShadow({ mode: "open" });
    const style = document.createElement("style");
    style.textContent = styles;
    shadow.append(style);

    let region: HTMLElement | undefined;
    try {
      if (!("page" in destination)) {
        const excerpt = htmlExcerpt(destination);
        if (excerpt) {
          // Measure the final size before placing the window at the viewport edge.
          await Promise.all(Array.from(excerpt.querySelectorAll("img"), (image) => image.decode()));
          region = excerpt;
        }
      } else if (session) {
        region = await renderPageRegion(session, destination, { width, height });
      }
    } catch (error) {
      console.warn("Could not render link destination", error);
    }
    if (popup !== host || !anchor.isConnected) {
      return;
    }

    if (region) {
      if ("page" in destination) {
        host.style.width = region.style.width;
        host.style.minWidth = `${Math.min(width, 100)}px`;
        if (root.classList.contains("invert-colors")) {
          region.classList.add("inverted");
        }
        const heading = document.createElement("header");
        const page = document.createElement("strong");
        page.textContent = `Page ${destination.page}`;
        heading.append(page);
        // A one-line note or citation already shows its full text in the crop.
        if (Number.parseFloat(region.style.height) > 56) {
          const description = document.createElement("span");
          description.textContent = title.split("\n").slice(1).join(" · ");
          heading.append(description);
        }
        shadow.append(heading);
      }
      shadow.append(region);
    } else {
      const fallback = document.createElement("div");
      fallback.className = "fallback";
      fallback.textContent = title;
      shadow.append(fallback);
    }
    document.body.append(host);
    const left = (rect.left + rect.right - host.offsetWidth) / 2;
    host.style.left = `${Math.max(margin, Math.min(left, window.innerWidth - margin - host.offsetWidth))}px`;
  }

  function enter(event: PointerEvent | FocusEvent) {
    if ("pointerType" in event && (event.pointerType === "touch" || event.buttons)) {
      return;
    }
    const anchor = (event.target as Element).closest("a");
    if (
      !anchor ||
      anchor === active ||
      (event.type === "focusin" && !anchor.matches(":focus-visible"))
    ) {
      return;
    }
    const preview = previews.get(anchor);
    if (preview) {
      dismiss();
      active = anchor;
      timer = window.setTimeout(() => show(anchor, preview), 300);
    }
  }

  function leave(event: PointerEvent | FocusEvent) {
    if (
      active?.contains(event.target as Node) &&
      !active.contains(event.relatedTarget as Node | null)
    ) {
      dismiss();
    }
  }

  root.addEventListener("pointerover", enter, { signal });
  root.addEventListener("pointerout", leave, { signal });
  root.addEventListener("focusin", enter, { signal });
  root.addEventListener("focusout", leave, { signal });
  root.addEventListener("pointerdown", dismiss, { signal });
  root.addEventListener("click", dismiss, { signal });
  window.addEventListener(
    "keydown",
    (event) => {
      if (event.key === "Escape") dismiss();
    },
    { signal },
  );
  window.addEventListener("scroll", dismiss, { signal, capture: true });
  window.addEventListener("resize", dismiss, { signal });
  window.addEventListener("blur", dismiss, { signal });

  return {
    previews,
    dismiss,
    dispose() {
      dismiss();
      listeners.abort();
    },
  };
}
