import { maskExclusions } from "@/lib/exclude-region";
import { acquirePdfDocument } from "@/lib/pdf-doc-registry";
import type {
  ActivityProgress,
  ConvertResult,
  ExcludeRegions,
  OcrPageImage,
} from "@/lib/types";
import {
  abortHybridSession,
  finishHybridSession,
  hybridPageOcr,
  startHybridSession,
} from "@/lib/ipc";

/** Thrown when a conversion is cancelled via its `isCancelled` signal. */
export class CancelledError extends Error {
  constructor() {
    super("conversion cancelled");
    this.name = "CancelledError";
  }
}

/**
 * Render scale for OCR pages (docs/design/00026 P1-6): 2.0 is ~144 DPI, which
 * PaddleOCR and the vision models read as well as the old 2.5 (~180 DPI) while
 * cutting the bitmap area by ~36%.
 */
const OCR_RENDER_SCALE = 2.0;
/** JPEG quality for the page payload; ~300 KB per page instead of ~2 MB PNG. */
const OCR_JPEG_QUALITY = 0.9;
/** Pages rendered ahead of the OCR call, hiding render latency behind it. */
const RENDER_LOOKAHEAD = 2;

/** Render one page to a base64 JPEG (no data-URL prefix). */
async function renderPage(
  doc: import("pdfjs-dist").PDFDocumentProxy,
  pageNum: number,
  exclusions?: ExcludeRegions | null,
): Promise<OcrPageImage | null> {
  const page = await doc.getPage(pageNum);
  try {
    const viewport = page.getViewport({ scale: OCR_RENDER_SCALE });
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.floor(viewport.width));
    canvas.height = Math.max(1, Math.floor(viewport.height));
    const ctx = canvas.getContext("2d");
    if (!ctx) return null;
    ctx.fillStyle = "#ffffff";
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    await page.render({ canvas, viewport }).promise;
    maskExclusions(ctx, canvas, pageNum, exclusions, OCR_RENDER_SCALE);
    const dataUrl = canvas.toDataURL("image/jpeg", OCR_JPEG_QUALITY);
    const comma = dataUrl.indexOf(",");
    // Canvas memory is released per page: the queue holds bitmaps of at most
    // RENDER_LOOKAHEAD pages, not of the whole document.
    canvas.width = 0;
    canvas.height = 0;
    return {
      page: pageNum,
      // The field keeps its historical name; the payload is a JPEG.
      imagePng: comma >= 0 ? dataUrl.slice(comma + 1) : dataUrl,
    };
  } finally {
    page.cleanup();
  }
}

/**
 * Yield OCR page images with a small prefetch pipeline: while the caller sends
 * page N to the backend, pages N+1 and N+2 are already being rasterised, so
 * canvas work and OCR inference overlap instead of alternating.
 *
 * The document is shared with the open preview when possible
 * (`pdf-doc-registry`), so a scanned PDF is parsed once for both.
 */
export async function* renderPdfPagesForOcr(
  path: string,
  pages: number[],
  exclusions?: ExcludeRegions | null,
): AsyncGenerator<OcrPageImage, void, void> {
  const handle = await acquirePdfDocument(path);
  try {
    const pending: Promise<OcrPageImage | null>[] = [];
    let next = 0;
    const startNext = () => {
      if (next >= pages.length) return;
      const pageNum = pages[next];
      next += 1;
      pending.push(renderPage(handle.doc, pageNum, exclusions));
    };
    for (let i = 0; i < RENDER_LOOKAHEAD; i += 1) startNext();

    while (pending.length > 0) {
      const image = await pending.shift();
      startNext();
      if (image) yield image;
    }
  } finally {
    handle.release();
  }
}

/**
 * Hybrid conversion with per-page streaming: render → send one page at a time
 * so the backend never holds the whole document's images. Text pages are
 * extracted once by the backend session.
 *
 * When no usable OCR provider is configured, no pages are rendered or sent -
 * the backend skips them and records which pages were skipped in the result.
 */
export async function convertWithOcr(
  path: string,
  pages: number[],
  /** Optional per-page progress for the status bar activity indicator. */
  onProgress?: (p: ActivityProgress | null) => void,
  /** Pollled between stages; when it turns true the session is aborted. */
  isCancelled?: () => boolean,
  /** Optional page-range spec (`"1-5,8,12-14"`) passed to the backend so text
   * extraction is limited to those pages. `undefined` converts the whole document. */
  pageRange?: string,
  /** Regions whose content must not be recognized. */
  exclusions?: ExcludeRegions | null,
): Promise<ConvertResult> {
  if (isCancelled?.()) throw new CancelledError();
  const session = await startHybridSession(path, pages, pageRange, exclusions);
  try {
    if (session.ocrConfigured) {
      let done = 0;
      onProgress?.({ phase: "ocr", current: 0, total: pages.length });
      for await (const img of renderPdfPagesForOcr(path, pages, exclusions)) {
        if (isCancelled?.()) throw new CancelledError();
        await hybridPageOcr(session.sessionId, img.page, img.imagePng);
        done += 1;
        onProgress?.({ phase: "ocr", current: done, total: pages.length });
      }
    }
    if (isCancelled?.()) throw new CancelledError();
    return await finishHybridSession(session.sessionId);
  } catch (e) {
    await abortHybridSession(session.sessionId).catch(() => undefined);
    throw e;
  } finally {
    onProgress?.(null);
  }
}