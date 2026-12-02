const HTML_PREVIEW_SCROLL_KEY = "tinymist-html-preview-scroll";

export function handleHtmlPreviewFrame(
  kind: string,
  payload: Uint8Array,
  decoder = new TextDecoder(),
): boolean {
  if (kind === "html") {
    replaceWithHtmlPreviewDocument(decoder.decode(payload));
    return true;
  }

  return false;
}

function storeHtmlPreviewScroll() {
  const root = document.documentElement;
  const maxX = Math.max(1, root.scrollWidth - window.innerWidth);
  const maxY = Math.max(1, root.scrollHeight - window.innerHeight);
  sessionStorage.setItem(
    HTML_PREVIEW_SCROLL_KEY,
    JSON.stringify({
      x: window.scrollX,
      y: window.scrollY,
      rx: window.scrollX / maxX,
      ry: window.scrollY / maxY,
    }),
  );
}

function restoreHtmlPreviewScroll() {
  const raw = sessionStorage.getItem(HTML_PREVIEW_SCROLL_KEY);
  if (!raw) {
    return;
  }
  sessionStorage.removeItem(HTML_PREVIEW_SCROLL_KEY);
  try {
    const pos = JSON.parse(raw);
    const root = document.documentElement;
    const maxX = Math.max(0, root.scrollWidth - window.innerWidth);
    const maxY = Math.max(0, root.scrollHeight - window.innerHeight);
    window.scrollTo(
      Number.isFinite(pos.rx) ? pos.rx * maxX : pos.x || 0,
      Number.isFinite(pos.ry) ? pos.ry * maxY : pos.y || 0,
    );
  } catch (err) {
    console.warn("failed to restore Typst HTML preview scroll", err);
  }
}

function replaceWithHtmlPreviewDocument(html: string) {
  storeHtmlPreviewScroll();
  document.open();
  document.write(html);
  document.close();

  const scheduleRestore = () =>
    requestAnimationFrame(() => requestAnimationFrame(restoreHtmlPreviewScroll));
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", scheduleRestore, { once: true });
  } else {
    scheduleRestore();
  }
}
