# DocCraft Changelog

All notable changes to DocCraft are documented in this folder. The format is
based on [Keep a Changelog](https://keepachangelog.com/), and this project
adheres to [Semantic Versioning](https://semver.org/).

DocCraft is a cross-platform **PDF → Markdown** and **Markdown → Excel**
desktop converter built with Tauri 2, React, TypeScript and
[`pdf-inspector`](https://crates.io/crates/pdf-inspector).

---

## [0.3.8] - 2027-01-01

This release makes large watermarked PDFs dramatically faster and lighter,
finishes the watermark cleanup on table pages, and polishes the desktop UI:
a black-and-white DocCraft app icon, live elapsed timers while a PDF is opened
or parsed, a compact page-range picker, a calmer segmented workspace switcher,
and quieter screenshot overlays without window animations.

### Added

- **Custom app icon (design scheme B)** — the default Tauri icon is replaced
  by a black-and-white mark: a white rounded tile with a hairline edge carrying
  a black `DC` monogram (the D's counter doubles as a minus bar). The SVG lives
  in `public/icon.svg` and `src-tauri/icons/icon.svg`, the whole Tauri icon set
  (`icon.png`, `icon.ico`, `icon.icns`, the `Square*Logo.png` tiles,
  `32x32`–`256x256`) was regenerated from it, and the web favicon now points at
  `/icon.svg` instead of the template's `/vite.svg`.
- **Live elapsed timers in the status bar** — the in-flight indicator now shows
  wall-clock time next to the current activity: a parse timer that starts when
  the `parse` phase begins and keeps ticking across its stage changes
  (decode → rebuild → assemble) without resetting, and an "Opening PDF" timer
  that covers `detect_pdf` while a chosen file is being opened. The duration is
  formatted as `12 s`, `1 m 5 s` or `1 h 2 m 3 s`, ticks twice a second so the
  displayed second changes promptly, and resets every time the task restarts.
- **"Write page markers" setting** (`includePageMarkers`, default on) — a new
  switch under **Settings → Text & Line Breaks** controls whether a
  `<!-- Page N -->` comment is written before each page of converted Markdown.
  It applies to the regular conversion path, the hybrid OCR session and the
  draw-table merge; when off, pages are joined without markers. Existing
  configurations keep the previous behaviour because the default is on.
- **Compact page-range picker** — the toolbar's always-visible text input is
  replaced by a quiet popover trigger showing `All N pages` or the current
  selection in compact form (e.g. `1–5, 8`). Inside, the **All pages** preset
  applies immediately and only **Custom** reveals the input, inline validation
  feedback (unrecognised format / page numbers outside `1..N`), live
  "Convert pages … · N total" summary and **Cancel / Apply** actions (Enter
  applies). Input is normalized: Chinese commas and `-`, `–`, `—`, `~` ranges
  are accepted, ranges are sorted, deduplicated and collapsed, and the output
  keeps the original document page numbers in its markers.
- **Watermark / filter stage timings** — `StageTimings` gains `watermarkMs`
  and `filterMs` (camelCase on the frontend), separating the document-wide
  watermark scan from rebuilding the pages it touches.
- **Manual large-PDF benchmark** — an ignored test `bench_convert_file`
  (`DOCCRAFT_BENCH_PDF=<file> cargo test --lib bench_convert_file -- --ignored
  --nocapture`) measures a full conversion and prints elapsed time, output size
  and stage timings, so watermark / large-document performance can be
  re-measured on real files.

### Changed

- **Watermark scan and large-PDF pipeline are linear and near zero-copy
  (design doc `00023` §11)** — the watermark scan is now two linear passes: a
  compact FNV-keyed `{last_page, page_count}` map plus a font-weight histogram
  (no heap strings retained for unique body text), and a median-centre check
  via `select_nth_unstable` only for the few cross-page candidates; `scan()`
  does O(1) work per item. `rebuild_pages_filtered` returns borrowed
  `PageTextRef`s (`Cow` markdown / line metadata) so untouched pages are never
  cloned, `convert.rs` writes page-by-page into one pre-sized output buffer
  using `paragraph::apply_page`, `HybridSession` holds an `Arc<FullExtraction>`
  plus per-page overrides instead of cloning the document, and PDFs are
  memory-mapped through `memmap2` (falling back to `fs::read`). Measured in a
  debug test build: 2000 pages went from 59.17 s / 147.8 MB peak working set to
  14.38–23.07 s / 73.1 MB; 6000 pages from 168.76 s / 402.2 MB to 85.79 s /
  150.7 MB; a 99.2 MB, 48 000-page watermarked PDF that previously did not
  finish in 1240 s (3.0 GB peak) now completes in 434.5 s with a 1024.8 MB
  peak. Watermark scan + filter rebuild stays linear (≈1 s at 2000 pages,
  3.70 s at 6000 pages, 18.3 s at 48 000 pages).
- **Local fallback for table pages in huge documents** — when
  `table_pages × items ≥ 8 000 000` or `items ≥ 300 000`, table pages are no
  longer handed to pdf-inspector's `extract_pages_markdown_mem(Some(pages))`
  (which re-decodes the whole document for a subset); they are rebuilt locally
  from the already-extracted items as GFM tables, with embedded watermark
  strings stripped afterwards. This removes the duplicate decode that
  dominated decode time and peak memory on large files (6000 pages: table
  markdown pass 122.3 s → 0 s).
- **New watermark rule R2b** — `repeated && pale && oversized` now matches on
  its own (no anchoring requirement), so tiled watermarks that pdf-inspector
  merges into differently-sized text items whose centres drift page to page
  (e.g. `CONFIDENTIALCONFIDENTIALCONFIDENTIAL`) are no longer missed.
- **Theme and language moved from the header into Settings** — the title bar
  keeps the update action and the settings gear only; **Settings → Interface &
  window** now opens with plain **Theme** (system / light / dark) and
  **Interface language** (system / English / 中文) selects that apply
  immediately and persist on their own, matching the card's row/select style.
- **Segmented workspace switcher in the header** — the three workspace tabs
  are restyled as a single segmented control: a glass-tinted rounded track
  holding borderless icon-free triggers where the active tab is a white card
  with a hairline border, soft shadow and a short underline indicator. Chinese
  tab labels gained spacing (`PDF 转 MD`, `图片 转 MD`, `MD 转 Excel`).
- **Preview header shows only elapsed time** — the Markdown preview header in
  PDF → Markdown now reads "Completed in {time}" (耗时 {time}); the character
  count is gone.
- **Shorter draw-table hints** — the tool tooltips read "Draw vertical lines" /
  "Draw horizontal lines" / "Merge column" (画竖线 / 画横线 / 合并列) instead of
  the long descriptive sentences.
- **Redundant ellipses dropped from progress strings** — loading / working
  labels ("Parsing document", "Decoding PDF", "Extracting", "Checking for
  updates", "Analyzing", "Loading configuration", …) no longer end in `…`
  while a spinner already conveys that the action is in flight.
- **Frontend dependencies refreshed** — React 19.3.1, Tailwind CSS 4.3.5,
  Vite 8.4.6, TypeScript 7.1.2, Tauri CLI 2.13.1, pdfjs-dist 6.5.438,
  radix-ui 1.10.1, lucide-react 1.98.0, highlight.js 11.13.0, shadcn 4.24.1,
  `@fontsource-variable/geist` 6.0.2, tailwind-merge 3.7.3 and
  tw-animate-css 1.5.0.

### Fixed

- **Watermark lines surviving on table pages (design doc `00023` §11.5)** —
  on the pdf-inspector whole-page Markdown fallback, oversized watermarks are
  promoted to Markdown headings and adjacent watermark items are merged onto
  one line (e.g. `#### 试用版 SAMPLE CONFIDENTIALCONFIDENTIALCONFIDENTIAL`),
  while `strip_markdown` only compared whole lines/cells for exact equality.
  It now strips a leading ATX heading marker and whole-line emphasis / inline
  code decoration, then checks with a word-break DP whether the normalized text
  consists solely of detected watermark strings — any leftover body text keeps
  the line unchanged, and table cells use the same check. Verified against
  `wm_500p.pdf`: the diagonal / tiled / stamp watermark headings on page 7 and
  the other table pages are removed, the watermark cell in table row 9 stays
  cleared, and a non-keyword notice ("版权所有 翻印必究") is kept by design.
- **Default right-click menu suppressed in the WebView** — a global
  `contextmenu` listener calls `preventDefault()` in `src/main.tsx`, covering
  the main window, snip overlays and the result popup. Only the browser default
  is suppressed; the event still propagates, so the app's own handlers
  (draw-table / exclude overlays' custom menus, right-click-to-cancel a snip,
  Radix `ContextMenu`) keep working.
- **No fade/slide transition on the screenshot overlay and result popup
  (Windows)** — the new `disable_window_animations` command sets
  `DWMWA_TRANSITIONS_FORCEDISABLED` on the calling window via
  `DwmSetWindowAttribute` before it is shown, so cancelling a capture no
  longer plays the DWM fade-out. It is applied per window without touching
  global system animation settings, is a no-op on other platforms, and adds
  the `Win32_Graphics_Dwm` feature to `windows-sys`.

### Removed

- The header `ThemeToggle` / `LanguageToggle` components
  (`src/components/theme-toggle.tsx`, `src/components/language-toggle.tsx`)
  and their header slots, superseded by the Settings selects.
- The character count in the Markdown preview header (the
  `preview.timeChars` string, replaced by `preview.time`).
- The plain toolbar page-range input with its label and tooltip
  (`toolbar.pageRangePlaceholder`, `toolbar.pageRangeHint`), replaced by the
  page-range picker; the toolbar remove-file button is now a fixed-size square
  `icon-sm` button with an accessible label.
