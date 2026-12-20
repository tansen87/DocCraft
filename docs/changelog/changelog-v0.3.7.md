# DocCraft Changelog

All notable changes to DocCraft are documented in this folder. The format is
based on [Keep a Changelog](https://keepachangelog.com/), and this project
adheres to [Semantic Versioning](https://semver.org/).

DocCraft is a cross-platform **PDF → Markdown** and **Markdown → Excel**
desktop converter built with Tauri 2, React, TypeScript and
[`pdf-inspector`](https://crates.io/crates/pdf-inspector).

---

## [0.3.7] - 2026-12-20

This release makes large PDFs responsive from detection to preview, turns the
settings page into an autosaving workspace with a calmer layout, and rounds out
the update / release flow on both GitHub and Gitee.

### Added

- **Large-PDF responsiveness (design doc `00026`)** — a per-page item index
  (`FullExtraction.item_ranges`) replaces the document-wide scan every page used
  to run, the unfiltered conversion path borrows the cached page markdowns
  instead of cloning them, and a conversion reports stage timings
  (`stageTimings`) plus `convert://progress` events so the status bar shows
  "parsing page n/total". `convert_cancel(jobId)` stops a run at its next
  checkpoint, and forced OCR over a document larger than 800 pages asks for
  confirmation first.
- **Single-pass extraction (00026 P1, on by default)** — `singlePassExtraction`
  decodes a PDF once: text pages are rebuilt from positioned items, and
  pdf-inspector's per-page markdown pass only runs for pages the local probes
  classify as tables or unreadable text (`core/layout_probe.rs`,
  `grid_rebuild::rebuild_document_from_items`). The extraction cache keeps one
  document within an adaptive budget (25% of free RAM, clamped to 128–512 MB).
  The OCR path reuses the preview's pdf.js document, renders at 2.0× as JPEG
  and prefetches two pages ahead, dropping each page payload from ~2 MB to
  ~300 KB. Turn the switch off for the exact two-pass output.
- **Windowed preview + page-level parallelism (00026 P2)** — the page grid only
  mounts cards inside the viewport (±1200 px overscan) inside a spacer sized
  from per-page aspect estimates, so a 3000-page document keeps ~20 live page
  wrappers instead of 3000. Per-page rebuilds and layout probes shard across up
  to 8 threads (`core/par.rs`) and reassemble in page order.
- **First-launch PP-OCR prompt** — the default OCR mode now uses the local
  engine, so the first launch after install checks whether the selected
  PP-OCR tier is present. When it is missing, a one-shot toast points to
  Settings → Models with an "Open settings" action (`take_first_run_ocr_prompt`).
- **Watermarked PDF test generator** — `script/gen_watermark_pdf.py` builds
  large watermarked PDFs (diagonal, tiled, vertical / upside-down stamps and a
  keyword-only watermark, with tables, figures and embedded CJK text) for
  performance testing of watermark detection and removal.
- **Gitee release sync** — `.github/workflows/sync-gitee-release.yml` mirrors a
  published GitHub release (or a tag dispatched by hand) to Gitee, in addition
  to the tag-triggered release workflow publishing signed artifacts to Gitee
  when `GITEE_TOKEN` is configured.

### Changed

- **Settings auto-save** — every edit is saved automatically (debounced ~600 ms
  after the last change, serialized so overlapping saves never race, flushed on
  unmount; a failed write raises an error toast). The footer save bar, the
  Save / Discard buttons, the per-section unsaved dots and the old manual-save
  flow are gone. The backend now re-registers the global screenshot hotkey only
  when the hotkey itself changes, so unrelated auto-saves no longer bounce it.
- **Default OCR mode is Image Page (Local)** — `ocrMode` defaults to
  `nonTextLocal` (local PaddleOCR for pages without extracted text); values a
  user already saved are kept.
- **Watermark filtering is on by default** — `stripWatermark` defaults to
  `true`; existing configurations that explicitly turned it off stay off.
- **Automatic update checks run once per day** — the startup check runs at most
  once per local calendar day, ~3 s after the first launch of that day, and the
  date is persisted as `lastAutoCheckDate`. Later launches the same day skip
  the request (a failed attempt still counts as that day's check); manual
  checks from the header button remain available.
- **Settings entry and page layout** — Settings moved out of the workspace tab
  strip to a gear icon with tooltip to the right of the theme toggle (the tab
  strip keeps the three workspaces). The card-header hint subtitles and the
  sub-section hint were removed, and layout-mode / layout-model descriptions
  were shortened.
- **About card replaces the standalone update card** — the final card in
  Settings shows the DocCraft name, tagline, current version, the update rows
  (update source, startup auto-check, skipped version) between the identity
  block and the links, GitHub and Gitee repository links with their brand
  icons, `© <year> tansen` and the MIT license. The update card no longer
  repeats the current version.
- **Release pipeline publishes on tag push** — `release.yml` now publishes a
  regular GitHub release immediately instead of a draft, and the Gitee publish
  step is marked `continue-on-error` so Gitee upload trouble cannot fail the
  GitHub release.

### Fixed

- **Gitee asset uploads** — `script/publish-gitee-release.mjs` sends
  fixed-length multipart bodies for Gitee attachments, fixing uploads that
  previously failed against the Gitee API.

### Removed

- The settings save bar / manual save flow, the "Check for updates" card and
  its sidebar entry, the old section-hint strings, and the now-unused
  `update.currentVersion` translation key.