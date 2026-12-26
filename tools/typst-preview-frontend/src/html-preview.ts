import { addLinkTitles } from "./link-hover";
import { installLinkPopup } from "./link-popup";

const HTML_PREVIEW_SCROLL_KEY = "tinymist-html-preview-scroll";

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

let popup: ReturnType<typeof installLinkPopup> | undefined;

function writeHtmlPreviewDocument(html: string) {
  popup?.dispose();
  storeHtmlPreviewScroll();
  document.open();
  document.write(html);
  document.close();

  const finish = () => {
    popup = installLinkPopup(document.body);
    addLinkTitles(document, {}, popup.previews);
    requestAnimationFrame(() => requestAnimationFrame(restoreHtmlPreviewScroll));
  };
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", finish, { once: true });
  } else {
    finish();
  }
}

export function replaceWithHtmlPreviewDocument(initialHtml: string, url: string) {
  const decoder = new TextDecoder();
  const comma = ",".charCodeAt(0);
  let lastHtml = initialHtml;

  function connect() {
    const ws = new WebSocket(url);
    ws.binaryType = "arraybuffer";
    ws.onopen = () => ws.send("current");
    ws.onmessage = (event) => {
      if (!(event.data instanceof ArrayBuffer)) {
        return;
      }
      const bytes = new Uint8Array(event.data);
      const separator = bytes.indexOf(comma);
      if (separator < 0 || decoder.decode(bytes.subarray(0, separator)).trim() !== "html") {
        return;
      }
      const html = decoder.decode(bytes.subarray(separator + 1));
      if (html !== lastHtml) {
        writeHtmlPreviewDocument(html);
        lastHtml = html;
      }
    };
    ws.onclose = () => {
      setTimeout(connect, 1000);
    };
  }

  writeHtmlPreviewDocument(initialHtml);
  connect();
}
