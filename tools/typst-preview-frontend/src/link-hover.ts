import type { RenderSession } from "@myriaddreamin/typst.ts/dist/esm/renderer.mjs";
import { installLinkPopup, type LinkPreview } from "./link-popup";

export type LinkDescriptions = Readonly<Record<string, readonly string[]>>;

function fragmentText(target: Element) {
  const source =
    target.tagName.toLowerCase() === "figure"
      ? (target.querySelector(":scope > figcaption") ?? target)
      : target;
  let rawText = "";
  const walk = (node: Node) => {
    if (node.nodeType === 3) {
      rawText += node.nodeValue ?? "";
      return;
    }
    if (node.nodeType !== 1) {
      return;
    }
    const tag = (node as Element).tagName.toLowerCase();
    if (tag === "style" || tag === "script") {
      return;
    }
    for (const child of node.childNodes) {
      walk(child);
    }
  };
  walk(source);
  return rawText.replace(/\s+/g, " ").trim();
}

function resolvePreview(
  anchor: Element,
  href: string,
  descriptions: LinkDescriptions,
): LinkPreview | undefined {
  if (!href.startsWith("#")) {
    return;
  }
  const location = anchor
    .getAttribute("onclick")
    ?.match(/^handleTypstLocation\(this, (\d+), ([^,]+), ([^)]+)\); return false$/);
  if (location) {
    const [, page, x, y] = location;
    const details = descriptions[`${page}, ${x}, ${y}`] ?? [];
    return {
      destination: { page: Number(page), x: Number(x), y: Number(y) },
      title: [`Page ${page}`, ...details].join("\n"),
    };
  }

  let id = href.slice(1);
  try {
    id = decodeURIComponent(id);
  } catch {
    // A malformed escape may be part of the literal ID.
  }
  const destination = anchor.ownerDocument.getElementById(id);
  if (destination) {
    const body = fragmentText(destination);
    return { destination, title: body ? `${href}\n${body}` : href };
  }
}

export function addLinkTitles(
  root: ParentNode,
  descriptions: LinkDescriptions = {},
  previews?: WeakMap<Element, LinkPreview>,
) {
  const svgNamespace = "http://www.w3.org/2000/svg";
  for (const anchor of root.querySelectorAll("a")) {
    const href = anchor.getAttribute("href") ?? anchor.getAttribute("xlink:href");
    const isSvg = anchor.namespaceURI === svgNamespace;
    const previous = isSvg ? anchor.querySelector(":scope > title") : null;
    const authored =
      anchor.hasAttribute("title") ||
      (previous && !previous.hasAttribute("data-tinymist-link-hover"));
    const preview = !authored && href ? resolvePreview(anchor, href, descriptions) : undefined;

    if (previews) {
      // Preserve accessible text without a second, native tooltip over the crop.
      const label = isSvg ? "aria-label" : "aria-description";
      const managed = previews.get(anchor);
      if (preview) {
        previous?.remove();
        const current = anchor.getAttribute(label);
        if (current === null || (current === managed?.title && current !== preview.title)) {
          anchor.setAttribute(label, preview.title);
        }
        previews.set(anchor, preview);
        continue;
      }
      if (managed) {
        previews.delete(anchor);
        if (anchor.getAttribute(label) === managed.title) {
          anchor.removeAttribute(label);
        }
      }
    }

    if (href === null || authored) {
      continue;
    }
    const doc = anchor.ownerDocument;
    const title = preview?.title ?? (href || doc.URL);
    if (isSvg) {
      const element = previous ?? doc.createElementNS(svgNamespace, "title");
      if (element.textContent !== title) {
        element.textContent = title;
      }
      if (!previous) {
        element.setAttribute("data-tinymist-link-hover", "");
        anchor.prepend(element);
      }
    } else {
      anchor.setAttribute("title", title);
    }
  }
}

let pagedLinkDescriptions: LinkDescriptions = {};
let pagedPopup: ReturnType<typeof installLinkPopup> | undefined;

export function installPagedLinkHover(root: HTMLElement, session: RenderSession) {
  const popup = installLinkPopup(root, session);
  pagedPopup = popup;
  return () => {
    popup.dispose();
    if (pagedPopup === popup) {
      pagedPopup = undefined;
    }
  };
}

export function setPagedLinkDescriptions(descriptions: LinkDescriptions) {
  pagedPopup?.dismiss();
  pagedLinkDescriptions = descriptions;
}

export function addPagedLinkTitles(root: SVGElement) {
  addLinkTitles(root, pagedLinkDescriptions, pagedPopup?.previews);
}
