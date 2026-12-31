import type { RenderSession } from "@myriaddreamin/typst.ts/dist/esm/renderer.mjs";

export interface PageTarget {
  page: number;
  x: number;
  y: number;
}

interface Size {
  width: number;
  height: number;
}

const previewScale = 1.3;

// Search in page-local points, independent of viewer zoom and page padding.
export function pageRegion(page: Size, { x, y }: PageTarget) {
  if (
    !(page.width > 0 && page.height > 0 && x >= 0 && x <= page.width && y >= 0 && y <= page.height)
  ) {
    return;
  }

  const width = Math.min(page.width, 720);
  const lo = {
    x: Math.max(0, Math.min(page.width - width, x - width / 2)),
    y: page.height <= 540 ? 0 : Math.max(0, y - 24),
  };
  return { lo, hi: { x: lo.x + width, y: Math.min(page.height, y + 540) } };
}

interface Bounds {
  left: number;
  top: number;
  right: number;
  bottom: number;
}

// A link identifies a point, not a box. Group painted scanlines around the
// destination until the next block of text, retaining captions and wrapped lines.
export function contentBounds(
  { data, width, height }: ImageData,
  targetY: number,
  pixelsPerPt: number,
): Bounds | undefined {
  // Use the margin as a background sample so tinted paper works too.
  const [red, green, blue] = data[3] ? data : [255, 255, 255];
  const bands: Bounds[] = [];
  let band: Bounds | undefined;
  for (let y = 0; y < height; y++) {
    let left = width;
    let right = 0;
    for (let x = 0, i = y * width * 4; x < width; x++, i += 4) {
      if (
        data[i + 3] &&
        (Math.abs(data[i] - red) > 10 ||
          Math.abs(data[i + 1] - green) > 10 ||
          Math.abs(data[i + 2] - blue) > 10)
      ) {
        left = Math.min(left, x);
        right = x + 1;
      }
    }
    if (left >= right) continue;
    if (!band || y - band.bottom > 2 * pixelsPerPt) {
      band = { left, right, top: y, bottom: y + 1 };
      bands.push(band);
    } else {
      band.left = Math.min(band.left, left);
      band.right = Math.max(band.right, right);
      band.bottom = y + 1;
    }
  }

  const first = bands.findIndex((b) => b.bottom >= targetY - pixelsPerPt);
  if (first < 0 || bands[first].top - targetY > 20 * pixelsPerPt) {
    return;
  }
  const box = { ...bands[first] };
  let next = first + 1;
  while (next < bands.length) {
    const row = bands[next];
    if (row.top - box.bottom > 9 * pixelsPerPt || next - first >= 12) break;
    box.left = Math.min(row.left, box.left);
    box.right = Math.max(row.right, box.right);
    box.bottom = row.bottom;
    next++;
  }

  // Leave a little breathing room without showing fragments of adjacent blocks.
  const padding = 12 * pixelsPerPt;
  box.top = Math.max(bands[first - 1]?.bottom ?? 0, box.top - padding);
  box.bottom = Math.min(bands[next]?.top ?? height, box.bottom + padding);
  box.left = Math.max(0, box.left - padding);
  box.right = Math.min(width, box.right + padding);
  return box;
}

export async function renderPageRegion(session: RenderSession, target: PageTarget, space: Size) {
  const pageOffset = target.page - 1;
  const page = session.retrievePagesInfo()[pageOffset];
  const region = page && pageRegion(page, target);
  if (!region) {
    return;
  }

  const { lo, hi } = region;
  // The renderer culls to the requested window but still paints relative to the
  // page origin. Bound the backing store even for unusually large Typst pages.
  const pixelsPerPt = Math.min(
    previewScale * Math.max(1, window.devicePixelRatio),
    2048 / Math.max(hi.x, hi.y),
  );
  if (pixelsPerPt < 0.5) {
    return;
  }
  const canvas = document.createElement("canvas");
  canvas.width = Math.ceil(hi.x * pixelsPerPt);
  canvas.height = Math.ceil(hi.y * pixelsPerPt);
  const context = canvas.getContext("2d");
  if (!context) {
    return;
  }
  await session.renderCanvas({
    canvas: context,
    pageOffset,
    window: region,
    pixelPerPt: pixelsPerPt,
    backgroundColor: "#ffffff",
    dataSelection: { body: true },
  });

  const x = Math.floor(lo.x * pixelsPerPt);
  const y = Math.floor(lo.y * pixelsPerPt);
  const image = context.getImageData(x, y, canvas.width - x, canvas.height - y);
  const bounds = contentBounds(image, target.y * pixelsPerPt - y, pixelsPerPt);
  if (!bounds) {
    return;
  }
  const { left, top, right, bottom } = bounds;
  const width = right - left;
  const height = bottom - top;
  const scale = Math.min(previewScale / pixelsPerPt, space.width / width, space.height / height);
  const crop = document.createElement("div");
  crop.className = "typst-link-region";
  crop.style.width = `${width * scale}px`;
  crop.style.height = `${height * scale}px`;
  canvas.style.width = `${canvas.width * scale}px`;
  canvas.style.left = `${-(x + left) * scale}px`;
  canvas.style.top = `${-(y + top) * scale}px`;

  const marker = document.createElement("span");
  marker.style.left = `${Math.max(15, (target.x * pixelsPerPt - x - left) * scale)}px`;
  marker.style.top = `${(target.y * pixelsPerPt - y - top) * scale}px`;
  crop.append(canvas, marker);
  return crop;
}

// HTML targets can contain links, scripts, duplicate IDs and document-wide styles.
// Rebuild just the reading content, without copying attributes or active elements.
const excerptTags = new Set(
  "h1 h2 h3 h4 h5 h6 p div br strong em b i sub sup code pre blockquote ul ol li figure figcaption table thead tbody tr th td".split(
    " ",
  ),
);

export function htmlExcerpt(target: Element) {
  const doc = target.ownerDocument;
  const excerpt = doc.createElement("div");
  excerpt.className = "excerpt";
  let remaining = 256;

  function copy(node: Node, parent: HTMLElement) {
    if (remaining === 0) {
      return;
    }
    remaining--;
    if (node.nodeType === 3) {
      parent.append(node.nodeValue?.slice(0, 2000) ?? "");
      return;
    }
    if (node.nodeType !== 1) {
      return;
    }
    const element = node as Element;
    const tag = element.tagName.toLowerCase();
    if (tag === "script" || tag === "style" || element.hasAttribute("hidden")) {
      return;
    }
    if (tag === "svg" || tag === "img") {
      // SVG loaded as an image is isolated from the live document.
      const image = doc.createElement("img");
      const src = element.getAttribute("src");
      if (tag === "svg") {
        image.src = `data:image/svg+xml,${encodeURIComponent(new XMLSerializer().serializeToString(element))}`;
      } else if (src?.startsWith("data:image/")) {
        image.src = src;
      } else {
        parent.append(element.getAttribute("alt") ?? "");
        return;
      }
      parent.append(image);
      return;
    }
    if (excerptTags.has(tag)) {
      const block = doc.createElement(tag);
      parent.append(block);
      parent = block;
    }
    for (const child of node.childNodes) {
      if (!remaining) {
        break;
      }
      copy(child, parent);
    }
  }

  copy(target, excerpt);
  if (/^h[1-6]$/i.test(target.tagName) && target.nextElementSibling) {
    copy(target.nextElementSibling, excerpt);
  }
  return excerpt.textContent?.trim() || excerpt.querySelector("img") ? excerpt : undefined;
}
