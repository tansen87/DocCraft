# DocCraft Changelog

All notable changes to DocCraft are documented in this folder. The format is
based on [Keep a Changelog](https://keepachangelog.com/), and this project
adheres to [Semantic Versioning](https://semver.org/).

DocCraft is a cross-platform **PDF → Markdown** and **Markdown → Excel**
desktop converter built with Tauri 2, React, TypeScript and
[`pdf-inspector`](https://crates.io/crates/pdf-inspector).

---

## [0.3.6] - 2026-12-17

This release adds opt-in **watermark filtering**, makes PDF parsing far
lighter on memory and releases that memory as soon as a file is removed,
switched or the window is hidden to the tray, and adds **Gitee** as a second
update source with matching release publishing.

### Added

- **Opt-in PDF watermark filtering** — new `stripWatermark` setting (default
  **off**) plus an optional `watermarkKeywords` list under Settings → Text &
  Line Breaks. When enabled, `core/watermark.rs` scans the whole document's
  positioned items for diagonal/vertical text, pale or oversized fill,
  watermark font names and cross-page repeated anchored strings, then drops
  them at item level from text pages and draw-table extraction and strips them
  at text level from GFM table cells and OCR results (AI OCR also gets a
  "ignore watermarks" prompt hint). Normal content (white banner headings,
  pale footnotes, rotated chart labels) is kept. See design doc `00023`.
- **Gitee update source** — Settings → Check for updates now has an **Update
  source** selector: **GitHub** (default) or **Gitee**
  (`gitee.com/tansen87/DocCraft`). The Gitee path resolves the newest release's
  `latest.json` asset through the Gitee API and feeds that URL to
  `tauri-plugin-updater`, so version comparison, download progress and
  minisign verification are identical to GitHub. Switching the source clears
  the cached check and re-checks in the background. See design doc `00025`.
- **Gitee release publishing** — `script/publish-gitee-release.mjs` (called
  from `.github/workflows/release.yml` on tag pushes when the `GITEE_TOKEN`
  secret is set) creates the Gitee release and uploads the signed installer,
  its `.sig` and a Gitee-pointed `latest.json`. v0.3.5 was published to Gitee
  with the same artifacts.

### Changed

- **PDF extraction cache is shared and zero-copy** — the single cache slot now
  stores `Arc<FullExtraction>` instead of deep-cloning the whole document on
  every lookup; the previous document is dropped *before* a different file is
  decoded, decoding happens outside the cache lock, and the file is read once
  and reused by both pdf-inspector passes. Extractions over 128 MB are used for
  the current operation but not retained.
- **Opening a file no longer parses the whole document** — `detect_pdf` now
  runs only pdf-inspector's metadata-only detector (~10–50 ms); the
  "empty extraction also needs OCR" check still happens at conversion time.
- **Settings copy** is platform-neutral for updates ("Release page" /
  "Download from release page"), and the update-source row participates in
  unsaved-change hints and settings search.
- **Tauri stack and dependencies upgraded** — Tauri 2.13.1, updater 2.14.1,
  dialog 2.9.0, opener 2.7.3, global-shortcut 2.4.1, clipboard-manager 2.5.0,
  `@tauri-apps/api` 2.13.0, `rust_xlsxwriter` 0.105.0, `xcap` 0.10.1 (plus
  `windows-sys` threading feature for working-set trimming), with test
  fixtures synced to the newer item types.

### Fixed

- **Deleting / switching a PDF releases its memory** — removing a batch item,
  clearing the list, leaving the workspace or switching files now calls the new
  `release_pdf_cache` backend command, so the cached full-document extraction
  no longer stays resident until another file is parsed. Pending extractions
  invalidated by a release/clear do not write their result back.
- **PDF preview resources are released properly** — `pdf-preview.tsx` cancels
  in-flight render tasks, zeroes every canvas and destroys the pdf.js loading
  task/document when switching files or unmounting.
- **Hiding to the system tray frees working memory** — closing the window to
  the tray clears the extraction, OCR engine, layout engine and screenshot
  frame caches, suspends the pdf.js preview (restored with its scroll position
  on resume) and trims the process working set on Windows.
- Watermark filtering stays byte-identical to the previous output while the
  setting is off; cached extraction results are never mutated by filters.