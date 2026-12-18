import { convertFileSrc } from "@tauri-apps/api/core";
import * as pdfjs from "pdfjs-dist";

/**
 * One pdf.js document per open PDF, shared by the preview and the OCR renderer
 * (docs/design/00026 P1-6).
 *
 * Before this, opening a scanned PDF parsed it twice: once for the preview and
 * once for `renderPdfPagesForOcr`. On a 100 MB file that is a second full parse
 * plus a second set of decoded page objects.
 *
 * Ownership stays with the preview (it created the loading task and destroys it
 * on dispose, docs/design/00024). If the preview is torn down while the OCR
 * renderer still holds the document, the destroy is deferred to the last
 * borrower instead of pulling the document out from under it - hiding the
 * window to the tray mid-conversion is a real case.
 */

interface SharedDocument {
  path: string;
  doc: pdfjs.PDFDocumentProxy;
  /** Destroys the loading task that owns `doc`. */
  destroy: () => void;
}

let shared: SharedDocument | null = null;
let borrowers = 0;
/** Destroy deferred because a borrower still holds an unregistered document. */
let deferredDestroy: (() => void) | null = null;

/** Publish the preview's document so other pipelines can reuse it. */
export function registerPdfDocument(
  path: string,
  doc: pdfjs.PDFDocumentProxy,
  destroy: () => void,
): void {
  shared = { path, doc, destroy };
}

/**
 * Withdraw a document (called right before the preview destroys it). Returns
 * `false` when a borrower still holds it, in which case the caller must NOT
 * destroy the loading task - the registry does it on the last release.
 */
export function unregisterPdfDocument(doc: pdfjs.PDFDocumentProxy | null): boolean {
  if (!shared || shared.doc !== doc) return true;
  if (borrowers > 0) {
    deferredDestroy = shared.destroy;
    shared = null;
    return false;
  }
  shared = null;
  return true;
}

/** A handle usable by a renderer, whether borrowed or owned. */
export interface PdfDocumentHandle {
  doc: pdfjs.PDFDocumentProxy;
  /** `true` when this handle created the document and must release it. */
  owned: boolean;
  release: () => void;
}

/**
 * Reuse the open preview document for `path`, or open a dedicated one when the
 * preview is not showing that file (batch conversion, suspended preview).
 */
export async function acquirePdfDocument(path: string): Promise<PdfDocumentHandle> {
  if (shared && shared.path === path) {
    borrowers += 1;
    let released = false;
    return {
      doc: shared.doc,
      owned: false,
      release: () => {
        if (released) return;
        released = true;
        borrowers -= 1;
        if (borrowers === 0 && deferredDestroy) {
          const destroy = deferredDestroy;
          deferredDestroy = null;
          destroy();
        }
      },
    };
  }
  const task = pdfjs.getDocument({ url: convertFileSrc(path) });
  const doc = await task.promise;
  return {
    doc,
    owned: true,
    release: () => {
      void task.destroy();
    },
  };
}