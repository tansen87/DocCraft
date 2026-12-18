import {
  memo,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { convertFileSrc } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import * as pdfjs from "pdfjs-dist";
import { FileText } from "lucide-react";
import { Skeleton } from "@/components/ui/skeleton";
import workerSrc from "pdfjs-dist/build/pdf.worker.min.mjs?url";

import { ScrollArea } from "@/components/ui/scroll-area";
import { useI18n } from "@/i18n";
import { cn } from "@/lib/utils";
import { registerPdfDocument, unregisterPdfDocument } from "@/lib/pdf-doc-registry";
import { GlassPanel } from "@/components/ui/glass-panel";

pdfjs.GlobalWorkerOptions.workerSrc = workerSrc;

const MAX_DPR = 1.5;
const RESIZE_DEBOUNCE_MS = 150;
const IO_BUFFER_PX = 600;
const DEFAULT_ASPECT = "0.7071";
/** Vertical gap between page cards (`gap-3`), also used by the offset math. */
const PAGE_GAP_PX = 12;
/** Mount pages this far above/below the viewport so scrolling stays ahead. */
const OVERSCAN_PX = 1200;
/** Never mount fewer than this many pages (tiny panes would mount 1-2). */
const MIN_WINDOW_PAGES = 6;

/**
 * The rendered page grid, virtualized (docs/design/00026 P2-8).
 *
 * Only the pages inside the current window are mounted - before this, a
 * 3000-page document mounted 3000 wrappers, 3000 canvases and 3000
 * IntersectionObserver targets and re-created the whole set every time an
 * aspect ratio arrived. Cards are absolutely positioned inside a spacer of the
 * estimated total height, so the scrollbar still reflects the document while
 * only ~20 nodes exist.
 *
 * The bitmaps live in canvases owned by the parent (via callback refs), so this
 * list stays pure with respect to props and free of state/context - memoizing
 * it keeps bulk language/theme re-renders of the surrounding panes from
 * rebuilding the mounted cards.
 */
const PageGrid = memo(function PageGrid({
  pages,
  offsets,
  heights,
  focusing,
  onPageSelect,
  renderPageOverlay,
  onWrapperRef,
  onCanvasRef,
}: {
  /** Mounted page numbers (1-indexed, ascending). */
  pages: number[];
  /** Top offset per page, indexed by page number. */
  offsets: number[];
  /** Estimated card height per page, indexed by page number. */
  heights: number[];
  focusing: number | null;
  onPageSelect?: (page: number) => void;
  renderPageOverlay?: (page: number) => ReactNode;
  onWrapperRef: (page: number) => (el: HTMLDivElement | null) => void;
  onCanvasRef: (page: number) => (el: HTMLCanvasElement | null) => void;
}) {
  return (
    <>
      {pages.map((page) => (
        <div
          key={page}
          data-page={page}
          ref={onWrapperRef(page)}
          onClick={onPageSelect ? () => onPageSelect(page) : undefined}
          role={onPageSelect ? "button" : undefined}
          style={{
            position: "absolute",
            left: 0,
            right: 0,
            top: offsets[page] ?? 0,
            height: heights[page],
          }}
          className={cn("w-full", onPageSelect && "cursor-pointer")}
        >
          {/* Ring/hover states live OUTSIDE the dark-mode invert filter
              so they always use the theme accent color, not the
              hue-rotated inverse of it. */}
          <div
            className={cn(
              "relative h-full w-full overflow-hidden rounded-md shadow-sm ring-1 ring-border/40 transition-shadow dark:shadow-none",
              onPageSelect && "hover:ring-2 hover:ring-primary/70",
              focusing === page && "ring-2 ring-primary",
            )}
          >
            <div className="h-full w-full overflow-hidden rounded-md bg-white dark:invert dark:hue-rotate-180">
              <canvas
                ref={onCanvasRef(page)}
                className="block h-auto w-full"
              />
            </div>
            {/* Overlays (exclusion regions) sit outside the dark-mode
                invert filter so their colors stay true to the theme. */}
            {renderPageOverlay?.(page)}
          </div>
        </div>
      ))}
    </>
  );
});

interface PdfPreviewProps {
  path: string;
  className?: string;
  /**
   * Request to scroll the preview to a page. The `seq` counter re-triggers
   * the scroll even when the same page is requested twice in a row.
   */
  scrollToPage?: { page: number; seq: number } | null;
  /** Called when a rendered page is clicked (page-link mode). */
  onPageSelect?: (page: number) => void;
  /**
   * Optional layer rendered on top of each page (1-indexed). Used by the
   * exclusion-region editor, which measures its own box to map CSS pixels to
   * PDF points.
   */
  renderPageOverlay?: (page: number) => ReactNode;
}

export function PdfPreview({
  path,
  className,
  scrollToPage,
  onPageSelect,
  renderPageOverlay,
}: PdfPreviewProps) {
  const { t } = useI18n();
  const surfaceRef = useRef<HTMLDivElement>(null);
  const wrapperRefs = useRef(new Map<number, HTMLDivElement>());
  const canvasRefs = useRef(new Map<number, HTMLCanvasElement>());
  const renderedRef = useRef(new Set<number>());
  const docRef = useRef<pdfjs.PDFDocumentProxy | null>(null);
  /** The pdf.js loading task owning the document + worker (for dispose). */
  const loadingTaskRef = useRef<ReturnType<typeof pdfjs.getDocument> | null>(
    null,
  );
  /** In-flight page render tasks, cancelled on dispose. */
  const renderTasksRef = useRef(new Map<number, { cancel: () => void }>());
  const lastPathRef = useRef<string | null>(null);
  const suspendedRef = useRef(false);
  /** True while the window is hidden to the tray (docs/design/00024). */
  const [suspended, setSuspended] = useState(false);
  const resizeTimer = useRef<ReturnType<typeof setTimeout> | undefined>(
    undefined,
  );
  const lastWidth = useRef(0);
  /** Page number just jumped to, briefly highlighted. */
  const [focusing, setFocusing] = useState<number | null>(null);
  const focusTimer = useRef<ReturnType<typeof setTimeout> | undefined>(
    undefined,
  );
  /**
   * Last scroll offset captured while the pane was visible. Switching tabs
   * hides views with `display:none`, which collapses the scroll container and
   * zeroes its offset - restore it when the pane is shown again so the linked
   * page stays put instead of being lost to the top of the document.
   */
  const savedScrollTopRef = useRef(0);
  const paneVisibleRef = useRef(true);

  const [pageCount, setPageCount] = useState<number | null>(null);
  const [status, setStatus] = useState<"loading" | "ready" | "error">(
    "loading",
  );
  const [visible, setVisible] = useState<ReadonlySet<number>>(new Set());
  const [aspects, setAspects] = useState<Record<number, string>>({});
  const [tick, setTick] = useState(0);
  /** Width available to a page card, measured once per resize. */
  const [colWidth, setColWidth] = useState(0);
  /** Scroll offset + viewport height of the pane, driving the mount window. */
  const [viewport, setViewport] = useState({ top: 0, height: 0 });
  /** IntersectionObserver watching the currently mounted cards. */
  const ioRef = useRef<IntersectionObserver | null>(null);

  // Stable callback refs handed to the memoized PageGrid so parent re-renders
  // (language/theme) don't cheapen the memo: the grid can rebuild its entries
  // without those callbacks changing identity on the parent's own re-render.
  //
  // The functions are cached per page on purpose. React invokes a changed
  // callback ref with `null` and then with the element on every render, so a
  // fresh closure per render would look like an unmount and wipe the
  // "already rendered" marks (and the IntersectionObserver membership) on every
  // scroll tick.
  //
  // The wrapper ref also maintains the IntersectionObserver membership: cards
  // mount and unmount as the window slides, so observing them once up front
  // (the previous approach) cannot work anymore.
  const wrapperRefFns = useRef(new Map<number, (el: HTMLDivElement | null) => void>());
  const canvasRefFns = useRef(new Map<number, (el: HTMLCanvasElement | null) => void>());

  const onWrapperRef = useCallback(
    (page: number) => {
      let fn = wrapperRefFns.current.get(page);
      if (!fn) {
        fn = (el: HTMLDivElement | null) => {
          const previous = wrapperRefs.current.get(page);
          if (previous === el) return;
          if (previous) {
            ioRef.current?.unobserve(previous);
            wrapperRefs.current.delete(page);
          }
          if (el) {
            wrapperRefs.current.set(page, el);
            ioRef.current?.observe(el);
          } else {
            // Cards that leave the window never emit an IO "leave" event, so
            // drop them here; otherwise `visible` grows to the whole document.
            setVisible((prev) => {
              if (!prev.has(page)) return prev;
              const next = new Set(prev);
              next.delete(page);
              return next;
            });
          }
        };
        wrapperRefFns.current.set(page, fn);
      }
      return fn;
    },
    [],
  );
  const onCanvasRef = useCallback(
    (page: number) => {
      let fn = canvasRefFns.current.get(page);
      if (!fn) {
        fn = (el: HTMLCanvasElement | null) => {
          if (el) {
            canvasRefs.current.set(page, el);
            return;
          }
          canvasRefs.current.delete(page);
          // The card left the window: its bitmap is gone, so the page must
          // render again when it comes back. Without this the remounted canvas
          // stays blank because the page is still marked as rendered.
          renderedRef.current.delete(page);
        };
        canvasRefFns.current.set(page, fn);
      }
      return fn;
    },
    [],
  );

  /**
   * Estimated layout of every page: cumulative top offsets and card heights.
   * Linear in `pageCount`, but the result only feeds the windowed render, so a
   * few thousand entries per aspect update is cheap.
   */
  const layout = useMemo(() => {
    const count = pageCount ?? 0;
    const offsets = new Array<number>(count + 1).fill(0);
    const heights = new Array<number>(count + 1).fill(0);
    let y = 0;
    for (let page = 1; page <= count; page += 1) {
      const ratio = Number(aspects[page] ?? DEFAULT_ASPECT) || 0.7071;
      const height = colWidth > 0 ? colWidth / ratio : 800;
      offsets[page] = y;
      heights[page] = height;
      y += height + PAGE_GAP_PX;
    }
    return { offsets, heights, total: Math.max(0, y - PAGE_GAP_PX) };
  }, [pageCount, aspects, colWidth]);

  /** Mounted page numbers: whatever intersects the viewport plus overscan. */
  const windowPages = useMemo(() => {
    const count = pageCount ?? 0;
    if (count === 0) return [] as number[];
    const leading = () =>
      Array.from(
        { length: Math.min(count, MIN_WINDOW_PAGES) },
        (_, i) => i + 1,
      );
    // Pane not measured yet (first paint, hidden pane): mount a small leading
    // window so the first screen still fills.
    if (viewport.height <= 0) return leading();
    const from = viewport.top - OVERSCAN_PX;
    const to = viewport.top + viewport.height + OVERSCAN_PX;
    const pages: number[] = [];
    // Offsets are monotonic, so scan from the first page whose card can still
    // be below `from` (a linear scan over 3000 numbers is ~microseconds and
    // avoids a hand-rolled binary search that must stay in sync with the
    // height estimates).
    for (let page = 1; page <= count; page += 1) {
      const top = layout.offsets[page];
      const bottom = top + layout.heights[page];
      if (bottom < from) continue;
      if (top > to) break;
      pages.push(page);
    }
    if (pages.length > 0) return pages;
    // Scrolled beyond the estimates (real pages turned out shorter than the
    // 0.7071 default): fall back to the page nearest the viewport.
    let nearest = 1;
    for (let page = 1; page <= count; page += 1) {
      if (layout.offsets[page] <= viewport.top) nearest = page;
      else break;
    }
    return [nearest];
  }, [pageCount, layout, viewport]);

  useEffect(() => {
    const el = surfaceRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    lastWidth.current = el.clientWidth;
    setColWidth(el.clientWidth);
    const ro = new ResizeObserver(() => {
      const w = el.clientWidth;
      if (Math.abs(w - lastWidth.current) > 4) {
        lastWidth.current = w;
        setColWidth(w);
        clearTimeout(resizeTimer.current);
        resizeTimer.current = setTimeout(() => {
          renderedRef.current.clear();
          for (const canvas of canvasRefs.current.values()) {
            canvas.width = 0;
            canvas.height = 0;
          }
          setTick((t) => t + 1);
        }, RESIZE_DEBOUNCE_MS);
      }
    });
    ro.observe(el);
    return () => {
      clearTimeout(resizeTimer.current);
      ro.disconnect();
    };
  }, []);

  /** Cancel in-flight renders, zero every canvas and destroy the pdf.js
   * document + worker. Safe to call repeatedly. */
  const disposeDocument = useCallback(() => {
    for (const task of renderTasksRef.current.values()) {
      try {
        task.cancel();
      } catch {
        /* already finished */
      }
    }
    renderTasksRef.current.clear();
    for (const canvas of canvasRefs.current.values()) {
      if (canvas.width > 0 || canvas.height > 0) {
        canvas.width = 0;
        canvas.height = 0;
        const ctx = canvas.getContext("2d");
        ctx?.clearRect(0, 0, 1, 1);
      }
    }
    renderedRef.current.clear();
    // Withdraw the shared handle before destroying the document so the OCR
    // renderer can never touch a disposed pdf.js document (00026 P1-6). When an
    // OCR run still borrows it, the registry defers the destroy to that run.
    const canDestroy = unregisterPdfDocument(docRef.current);
    docRef.current = null;
    const task = loadingTaskRef.current;
    loadingTaskRef.current = null;
    if (task && canDestroy) void task.destroy();
  }, []);

  // Suspend while hidden to the tray: drop the pdf.js document and bitmaps.
  // Resume reloads the same path (the saved scroll offset is restored).
  useEffect(() => {
    let alive = true;
    const unlisten: Array<() => void> = [];
    const bind = (event: string, handler: () => void) => {
      void listen(event, handler)
        .then((u) => {
          if (alive) unlisten.push(u);
          else u();
        })
        .catch(() => {});
    };
    bind("app://suspend", () => {
      // Snapshot the viewport offset while the window is still laid out.
      const viewport = surfaceRef.current?.closest(
        '[data-slot="scroll-area-viewport"]',
      ) as HTMLElement | null;
      if (viewport && viewport.clientHeight > 0) {
        savedScrollTopRef.current = viewport.scrollTop;
      }
      suspendedRef.current = true;
      setSuspended(true);
    });
    bind("app://resume", () => {
      suspendedRef.current = false;
      setSuspended(false);
    });
    return () => {
      alive = false;
      unlisten.forEach((u) => u());
    };
  }, []);

  useEffect(() => {
    const pathChanged = lastPathRef.current !== path;
    if (pathChanged) {
      lastPathRef.current = path;
      savedScrollTopRef.current = 0;
      setAspects({});
    }

    // Drop whatever the previous run owned (old path / suspend).
    disposeDocument();
    setVisible(new Set());

    if (suspended) {
      // Keep `aspects` so page placeholders keep their height and the saved
      // scroll offset still maps to the same page on resume.
      setStatus("loading");
      setPageCount(null);
      return;
    }

    let cancelled = false;
    setStatus("loading");
    setPageCount(null);
    savedScrollTopRef.current = pathChanged ? 0 : savedScrollTopRef.current;

    const task = pdfjs.getDocument({ url: convertFileSrc(path) });
    loadingTaskRef.current = task;
    task.promise
      .then((doc) => {
        if (cancelled) return;
        docRef.current = doc;
        // Publish the open document so the OCR renderer reuses this parse
        // instead of parsing the same file a second time (00026 P1-6).
        registerPdfDocument(path, doc, () => void task.destroy());
        setPageCount(doc.numPages);
        setStatus("ready");
      })
      .catch(() => {
        if (!cancelled) setStatus("error");
      });

    return () => {
      cancelled = true;
      disposeDocument();
    };
  }, [path, suspended, disposeDocument]);

  // Snapshot the scroll offset while visible and restore it once the pane is
  // shown again (workspace tabs hide inactive views with display:none, which
  // wipes the scroll container's offset). The offset keeps updating from real
  // scroll events only while the viewport still has a box, so the hide-time
  // collapse to 0 cannot clobber the snapshot.
  useEffect(() => {
    const surface = surfaceRef.current;
    const viewport = surface?.closest(
      '[data-slot="scroll-area-viewport"]',
    ) as HTMLElement | null;
    if (!viewport) return;

    const onScroll = () => {
      if (
        paneVisibleRef.current &&
        !suspendedRef.current &&
        viewport.clientHeight > 0
      ) {
        savedScrollTopRef.current = viewport.scrollTop;
      }
    };
    const io = new IntersectionObserver((entries) => {
      for (const entry of entries) {
        if (entry.isIntersecting) {
          paneVisibleRef.current = true;
          if (savedScrollTopRef.current > 0) {
            const top = savedScrollTopRef.current;
            savedScrollTopRef.current = 0;
            viewport.scrollTop = top;
          }
        } else {
          paneVisibleRef.current = false;
        }
      }
    });
    viewport.addEventListener("scroll", onScroll, { passive: true });
    io.observe(viewport);
    return () => {
      viewport.removeEventListener("scroll", onScroll);
      io.disconnect();
    };
  }, [status]);

  useEffect(() => {
    if (status !== "ready" || !pageCount) return;
    const root =
      (surfaceRef.current?.closest(
        '[data-slot="scroll-area-viewport"]',
      ) as Element | null) ?? null;
    const io = new IntersectionObserver(
      (entries) => {
        setVisible((prev) => {
          let changed = false;
          const next = new Set(prev);
          for (const entry of entries) {
            const idx = Number((entry.target as HTMLElement).dataset.page);
            if (Number.isNaN(idx)) continue;
            if (entry.isIntersecting) {
              if (!next.has(idx)) {
                next.add(idx);
                changed = true;
              }
            } else if (next.delete(idx)) {
              changed = true;
            }
          }
          return changed ? next : prev;
        });
      },
      { root, rootMargin: `${IO_BUFFER_PX}px 0px` },
    );
    ioRef.current = io;
    for (const el of wrapperRefs.current.values()) io.observe(el);

    // Track the pane's scroll offset: it decides which pages are mounted.
    const viewportEl = root as HTMLElement | null;
    let frame = 0;
    const measure = () => {
      frame = 0;
      if (!viewportEl) return;
      setViewport((prev) =>
        prev.top === viewportEl.scrollTop &&
        prev.height === viewportEl.clientHeight
          ? prev
          : { top: viewportEl.scrollTop, height: viewportEl.clientHeight },
      );
    };
    const onScroll = () => {
      if (!frame) frame = requestAnimationFrame(measure);
    };
    viewportEl?.addEventListener("scroll", onScroll, { passive: true });
    measure();
    return () => {
      if (frame) cancelAnimationFrame(frame);
      viewportEl?.removeEventListener("scroll", onScroll);
      io.disconnect();
      if (ioRef.current === io) ioRef.current = null;
    };
  }, [status, pageCount, path]);

  useEffect(() => {
    if (status !== "ready" || !pageCount) return;
    const doc = docRef.current;
    if (!doc) return;
    let cancelled = false;

    const renderPage = async (pageNum: number) => {
      if (
        cancelled ||
        suspendedRef.current ||
        renderedRef.current.has(pageNum)
      )
        return;
      const canvas = canvasRefs.current.get(pageNum);
      const wrapper = wrapperRefs.current.get(pageNum);
      if (!canvas || !wrapper) return;
      try {
        const page = await doc.getPage(pageNum);
        if (cancelled || suspendedRef.current) return;
        const width = colWidth || surfaceRef.current?.clientWidth || 600;
        const dpr = Math.min(window.devicePixelRatio || 1, MAX_DPR);
        const base = page.getViewport({ scale: 1 });
        const scale = (width * dpr) / base.width;
        const viewport = page.getViewport({ scale });
        canvas.width = Math.floor(viewport.width);
        canvas.height = Math.floor(viewport.height);
        const ctx = canvas.getContext("2d");
        if (ctx) {
          ctx.fillStyle = "#ffffff";
          ctx.fillRect(0, 0, canvas.width, canvas.height);
        }
        const renderTask = page.render({ canvas, viewport });
        renderTasksRef.current.set(pageNum, renderTask);
        await renderTask.promise;
        renderTasksRef.current.delete(pageNum);
        if (cancelled || suspendedRef.current) return;
        const ratio = base.width / base.height;
        setAspects((prev) =>
          prev[pageNum] ? prev : { ...prev, [pageNum]: ratio.toFixed(4) },
        );
        renderedRef.current.add(pageNum);
        page.cleanup();
      } catch {
        renderTasksRef.current.delete(pageNum);
        // A cancelled render (dispose / resize) should be retried later; only
        // real failures are marked as rendered so they are not retried forever.
        if (!cancelled && !suspendedRef.current) {
          renderedRef.current.add(pageNum);
        }
      }
    };

    const targets = [...visible].filter((p) => !renderedRef.current.has(p));
    void Promise.all(targets.map(renderPage));

    return () => {
      cancelled = true;
    };
  }, [status, pageCount, tick, path, visible, colWidth]);

  useEffect(() => {
    for (const [pageNum, canvas] of canvasRefs.current) {
      if (!visible.has(pageNum) && (canvas.width > 0 || canvas.height > 0)) {
        canvas.width = 0;
        canvas.height = 0;
        renderedRef.current.delete(pageNum);
      }
    }
  }, [visible]);

  // Jump to a requested page (status bar notice chips / Markdown page-link).
  // With a windowed grid the target card is usually not mounted yet, so scroll
  // to its estimated offset first (which mounts it), then refine against the
  // real element on the next frame. Far jumps land instantly so 1000-page
  // documents still hop in well under the acceptance budget.
  useEffect(() => {
    if (!scrollToPage || status !== "ready") return;
    const viewportEl = surfaceRef.current?.closest(
      '[data-slot="scroll-area-viewport"]',
    ) as HTMLElement | null;
    const target = scrollToPage.page;
    const estimated = layout.offsets[target] ?? 0;
    const delta = estimated - (viewportEl?.scrollTop ?? 0);
    const near = viewportEl
      ? Math.abs(delta) < viewportEl.clientHeight * 3
      : false;
    if (viewportEl) {
      viewportEl.scrollTo({
        top: Math.max(0, estimated - 8),
        behavior: near ? "smooth" : "auto",
      });
    }
    // Refine once the card for the target page exists (window slide + paint).
    let frame = 0;
    let tries = 0;
    const settle = () => {
      frame = 0;
      const el = wrapperRefs.current.get(target);
      if (!el) {
        if (tries < 30) {
          tries += 1;
          frame = requestAnimationFrame(settle);
        }
        return;
      }
      const vp = surfaceRef.current?.closest(
        '[data-slot="scroll-area-viewport"]',
      ) as HTMLElement | null;
      if (!vp) {
        el.scrollIntoView({ block: "start" });
        return;
      }
      const offset =
        el.getBoundingClientRect().top - vp.getBoundingClientRect().top;
      if (Math.abs(offset) > 2) {
        vp.scrollTo({
          top: Math.max(0, vp.scrollTop + offset - 8),
          behavior: near ? "smooth" : "auto",
        });
      }
    };
    frame = requestAnimationFrame(settle);

    setFocusing(target);
    clearTimeout(focusTimer.current);
    focusTimer.current = setTimeout(() => setFocusing(null), 1200);
    return () => {
      if (frame) cancelAnimationFrame(frame);
      clearTimeout(focusTimer.current);
    };
  }, [scrollToPage, status, layout]);

  return (
    <GlassPanel
      className={cn(
        "flex min-h-0 min-w-0 flex-col overflow-hidden rounded-xl select-none",
        className,
      )}
    >
      <div className="flex items-center gap-2 border-b px-3 py-2">
        <span className="flex size-5 items-center justify-center text-primary">
          <FileText className="size-4" />
        </span>
        <p className="text-sm font-medium">{t("preview.pdf")}</p>
        <span className="ml-auto text-xs text-muted-foreground">
          {status === "loading"
            ? t("preview.loading")
            : status === "error"
              ? t("preview.loadFailed")
              : t("preview.totalPages", { count: pageCount ?? 0 })}
        </span>
      </div>

      <div className="min-h-0 flex-1">
        <ScrollArea className="h-full">
          <div
            ref={surfaceRef}
            className="relative flex flex-col items-center gap-3 bg-muted/40 p-3"
            style={
              status === "ready" && pageCount
                ? { height: layout.total + 24 }
                : undefined
            }
          >
            {status === "loading" && (
              <div className="flex flex-col items-center gap-4 py-16">
                <Skeleton className="h-[280px] w-[200px] rounded-md" />
                <Skeleton className="h-[280px] w-[200px] rounded-md" />
                <Skeleton className="h-[280px] w-[200px] rounded-md" />
              </div>
            )}
            {status === "error" && (
              <div className="px-6 py-16 text-center text-xs text-muted-foreground">
                {t("preview.cannotPreview")}
              </div>
            )}
            {status === "ready" && pageCount ? (
              <PageGrid
                pages={windowPages}
                offsets={layout.offsets}
                heights={layout.heights}
                focusing={focusing}
                onPageSelect={onPageSelect}
                renderPageOverlay={renderPageOverlay}
                onWrapperRef={onWrapperRef}
                onCanvasRef={onCanvasRef}
              />
            ) : null}
          </div>
        </ScrollArea>
      </div>
    </GlassPanel>
  );
}
