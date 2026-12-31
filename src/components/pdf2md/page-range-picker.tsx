import { useEffect, useMemo, useRef, useState } from "react";
import { ChevronDown } from "lucide-react";

import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "@/components/ui/popover";
import { useI18n } from "@/i18n";
import { cn } from "@/lib/utils";

type RangePreset = "all" | "custom";

interface ParsedRange {
  ok: true;
  pages: number[];
  /** Compact display label, e.g. `1–5, 8`. Empty when all pages are selected. */
  label: string;
  /** ASCII spec accepted by the frontend/backend page-range parsers. */
  spec: string;
  count: number;
}

interface RangeError {
  ok: false;
  code: "format" | "range";
}

type ParseResult = ParsedRange | RangeError;

function isAllRange(raw: string): boolean {
  return raw.trim().length === 0;
}

/**
 * Parse a page-range spec matching the backend syntax (`1-5, 8, 12-14`).
 * Empty input means the whole document. Strict validation lets the picker
 * explain mistakes inline instead of silently converting the wrong pages.
 */
function parseRangeSpec(raw: string, pageCount: number): ParseResult {
  const spec = raw.trim();
  if (!spec) {
    return { ok: true, pages: [], label: "", spec: "", count: 0 };
  }

  const pages = new Set<number>();
  const tokens = spec
    .replace(/，/g, ",")
    .split(",")
    .map((token) => token.trim())
    .filter(Boolean);

  if (tokens.length === 0) {
    return { ok: false, code: "format" };
  }

  for (const token of tokens) {
    const match = token.match(/^(\d+)\s*[-–—~]\s*(\d+)$/);
    if (match) {
      let start = Number(match[1]);
      let end = Number(match[2]);
      if (start > end) [start, end] = [end, start];
      if (start < 1 || (pageCount > 0 && end > pageCount)) {
        return { ok: false, code: "range" };
      }
      for (let page = start; page <= end; page += 1) pages.add(page);
    } else if (/^\d+$/.test(token)) {
      const page = Number(token);
      if (page < 1 || (pageCount > 0 && page > pageCount)) {
        return { ok: false, code: "range" };
      }
      pages.add(page);
    } else {
      return { ok: false, code: "format" };
    }
  }

  if (pages.size === 0) {
    return { ok: false, code: "format" };
  }

  const sorted = [...pages].sort((a, b) => a - b);
  const label = formatRanges(sorted);
  return {
    ok: true,
    pages: sorted,
    label,
    spec: label.replace(/–/g, "-"),
    count: sorted.length,
  };
}

/** Collapse consecutive page numbers into ranges: `[1,2,3,5]` -> `1–3, 5`. */
function formatRanges(pages: number[]): string {
  const parts: string[] = [];
  let start = pages[0];
  let previous = pages[0];

  for (let i = 1; i <= pages.length; i += 1) {
    const current = pages[i];
    if (current === previous + 1) {
      previous = current;
      continue;
    }
    parts.push(start === previous ? String(start) : `${start}–${previous}`);
    start = current;
    previous = current;
  }
  return parts.join(", ");
}

export interface PageRangePickerProps {
  /** Optional page-range spec (`"1-5,8,12-14"`); empty converts all pages. */
  value: string;
  onChange: (value: string) => void;
  /** Total pages in the document; 0 while detection is still running. */
  pageCount: number;
  disabled?: boolean;
}

/**
 * Compact toolbar page-range picker.
 *
 * Collapsed state is a single quiet trigger showing `All N pages` or the
 * selected ranges (e.g. `1–5, 8`). Presets apply immediately; only "Custom"
 * reveals the text input, validation feedback and apply/cancel actions.
 */
export function PageRangePicker({
  value,
  onChange,
  pageCount,
  disabled,
}: PageRangePickerProps) {
  const { t } = useI18n();
  const [open, setOpen] = useState(false);
  const [preset, setPreset] = useState<RangePreset>("all");
  const [draft, setDraft] = useState("");
  const inputRef = useRef<HTMLInputElement>(null);

  const applied = useMemo(
    () => parseRangeSpec(value, pageCount),
    [value, pageCount],
  );

  const triggerLabel = useMemo(() => {
    if (isAllRange(value)) {
      return pageCount > 0
        ? t("pageRange.all", { count: pageCount })
        : t("pageRange.allShort");
    }
    return applied.ok && applied.label ? applied.label : value.trim();
  }, [applied, pageCount, t, value]);

  const draftResult = useMemo(
    () => parseRangeSpec(draft, pageCount),
    [draft, pageCount],
  );

  useEffect(() => {
    if (disabled) setOpen(false);
  }, [disabled]);

  useEffect(() => {
    if (!open || preset !== "custom") return;
    const id = window.requestAnimationFrame(() => {
      inputRef.current?.focus();
      inputRef.current?.select();
    });
    return () => window.cancelAnimationFrame(id);
  }, [open, preset]);

  function detectPreset(raw: string): RangePreset {
    return isAllRange(raw) ? "all" : "custom";
  }

  function handleOpenChange(next: boolean) {
    setOpen(next);
    if (next) {
      const initial = detectPreset(value);
      setPreset(initial);
      setDraft(initial === "custom" ? value.trim() : "");
    }
  }

  function applySpec(spec: string) {
    onChange(spec);
    setOpen(false);
  }

  function applyCustom() {
    if (!draftResult.ok) {
      inputRef.current?.focus();
      return;
    }
    applySpec(draftResult.count === 0 ? "" : draftResult.spec);
  }

  const feedback = (() => {
    if (preset === "all") {
      return pageCount > 0
        ? t("pageRange.convertAll", { count: pageCount })
        : t("pageRange.convertAllShort");
    }
    const result = draftResult;
    if (!result.ok) {
      if (result.code === "range") {
        return pageCount > 0
          ? t("pageRange.errorRange", { count: pageCount })
          : t("pageRange.errorRangeMin");
      }
      return t("pageRange.errorFormat");
    }
    if (result.count === 0) {
      return pageCount > 0
        ? t("pageRange.convertAll", { count: pageCount })
        : t("pageRange.convertAllShort");
    }
    return t("pageRange.convertRange", {
      range: result.label,
      count: result.count,
    });
  })();

  const hasError = preset === "custom" && !draftResult.ok;

  const presetButtonClass = (target: RangePreset) =>
    cn(
      "h-7 rounded-md px-2.5 text-xs transition-colors",
      preset === target
        ? "bg-primary text-primary-foreground"
        : "bg-muted text-muted-foreground hover:bg-muted/80 hover:text-foreground",
    );

  return (
    <Popover open={open} onOpenChange={handleOpenChange}>
      <PopoverTrigger asChild>
        <button
          type="button"
          disabled={disabled}
          aria-label={t("toolbar.pageRange")}
          className={cn(
            "inline-flex h-8 shrink-0 items-center gap-1.5 rounded-md px-2 text-sm transition-colors hover:bg-muted focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring/50 disabled:pointer-events-none disabled:opacity-50",
            open && "bg-muted",
          )}
        >
          <span
            className={cn(
              "whitespace-nowrap",
              isAllRange(value) && "text-muted-foreground",
            )}
          >
            {triggerLabel}
          </span>
          <ChevronDown
            className={cn(
              "size-3.5 shrink-0 text-muted-foreground transition-transform",
              open && "rotate-180",
            )}
          />
        </button>
      </PopoverTrigger>

      <PopoverContent
        side="bottom"
        align="start"
        sideOffset={6}
        className="w-[272px] rounded-xl p-3"
      >
        <div className="mb-2.5 flex items-center justify-between">
          <span className="text-xs font-semibold tracking-[-0.005em]">
            {t("toolbar.pageRange")}
          </span>
          {pageCount > 0 ? (
            <span className="font-mono text-[10px] text-muted-foreground">
              {t("pageRange.total", { count: pageCount })}
            </span>
          ) : null}
        </div>

        <div className="flex items-center gap-1.5" role="group">
          <button
            type="button"
            onClick={() => applySpec("")}
            className={presetButtonClass("all")}
          >
            {pageCount > 0
              ? t("pageRange.all", { count: pageCount })
              : t("pageRange.allShort")}
          </button>
          <button
            type="button"
            onClick={() => {
              setPreset("custom");
              setDraft((prev) => prev || (isAllRange(value) ? "" : value.trim()));
            }}
            className={presetButtonClass("custom")}
          >
            {t("pageRange.custom")}
          </button>
        </div>

        {preset === "custom" ? (
          <div className="mt-2.5">
            <Input
              ref={inputRef}
              value={draft}
              onChange={(e) => setDraft(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  e.preventDefault();
                  applyCustom();
                }
              }}
              inputMode="numeric"
              autoComplete="off"
              placeholder={t("pageRange.placeholder")}
              aria-label={t("pageRange.custom")}
              aria-describedby="page-range-feedback"
              className={cn(
                "h-8 rounded-md text-xs",
                hasError && "border-foreground/40 bg-foreground/[0.03]",
              )}
            />
            <p
              id="page-range-feedback"
              aria-live="polite"
              className={cn(
                "mt-1.5 min-h-4 text-[11px] leading-snug",
                hasError ? "text-foreground/75" : "text-muted-foreground",
              )}
            >
              {feedback}
            </p>
            <div className="mt-2 flex justify-end gap-1.5">
              <Button
                type="button"
                variant="ghost"
                size="sm"
                onClick={() => setOpen(false)}
                className="h-7 rounded-md px-2.5 text-xs"
              >
                {t("pageRange.cancel")}
              </Button>
              <Button
                type="button"
                size="sm"
                onClick={applyCustom}
                className="h-7 rounded-md px-2.5 text-xs"
              >
                {t("pageRange.apply")}
              </Button>
            </div>
          </div>
        ) : (
          <p
            id="page-range-feedback"
            aria-live="polite"
            className="mt-2 text-[11px] leading-snug text-muted-foreground"
          >
            {feedback}
          </p>
        )}
      </PopoverContent>
    </Popover>
  );
}
