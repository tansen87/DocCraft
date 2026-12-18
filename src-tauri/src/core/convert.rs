use std::time::Instant;

use pdf_inspector::PdfError;

use crate::core::{extract_cache, grid_rebuild, paragraph, watermark};
use crate::core::watermark::WatermarkOptions;
use crate::models::{ConvertResult, DetectResult, ExcludeRegions, ParagraphMode};

/// Detect-only path: classification + per-page OCR routing signals.
///
/// Uses pdf-inspector's metadata-only detector (`detect_only`, ~10-50ms) and
/// deliberately does NOT run a full text extraction or touch the extraction
/// cache: opening / adding a PDF must not allocate a whole document's
/// `TextItem`s (docs/design/00024 §5.3). Pages whose extraction comes up empty
/// without being flagged by the detector are still picked up at conversion
/// time (`merge_ocr_pages` / `start_session`), so conversion results are
/// unchanged.
pub fn detect_pdf(path: &str) -> Result<DetectResult, PdfError> {
  let det = pdf_inspector::detect_pdf(path)?;
  Ok(DetectResult::from(&det))
}

/// Cooperative control for one conversion: soft cancel + stage progress
/// (docs/design/00026 P0-3).
///
/// Both callbacks are optional, so batch / CLI callers keep the old behaviour
/// by passing an empty [`ConvertRun::default`].
#[derive(Default)]
pub struct ConvertRun<'a> {
  /// Polled between stages (and inside the per-page rebuild). pdf-inspector's
  /// own decode cannot be interrupted, so a cancel during decoding takes
  /// effect as soon as the decode returns.
  pub cancel: Option<&'a dyn Fn() -> bool>,
  /// `(stage, current_pages, total_pages)`; stage is one of `read`, `markdown`,
  /// `items`, `rebuild`, `paragraph`.
  pub progress: Option<&'a dyn Fn(&'static str, u32, u32)>,
}

impl ConvertRun<'_> {
  fn cancelled(&self) -> bool {
    self.cancel.is_some_and(|cancel| cancel())
  }

  fn tick(&self, stage: &'static str, current: u32, total: u32) {
    if let Some(progress) = self.progress {
      progress(stage, current, total);
    }
  }
}
///
/// The document is loaded and extracted once per stage: fast metadata-only
/// detection, per-page markdown + layout classification, and a second pass
/// with positioned items for line-break reconstruction. When `use_cache` is
/// on, the per-page markdowns and positioned items are reused from the shared
/// extraction cache (populated by an earlier detection of the same file).
///
/// When `page_range` is `Some`, only those pages participate in the output
/// (see [`grid_rebuild::rebuild_document_for_pages`]) while each keeps its
/// original document page number in its marker.
///
/// `exclusions` removes the content of user-drawn rectangles from the output
/// (see [`grid_rebuild::rebuild_pages_excluding`]).
///
/// `text_separator` joins the text items on a rebuilt visual line - the app's
/// "文本连接符" setting, kept consistent with the OCR engine (see
/// [`grid_rebuild::rebuild_pages`]).
///
/// `paragraph_mode` decides how visual lines are joined into paragraphs after
/// the (possibly excluded) page markdowns are rebuilt - see
/// [`paragraph::apply`]. The policy runs on the cached line-per-visual-line
/// form, so switching it never re-decodes the document.
pub fn convert_pdf(
  path: &str,
  use_cache: bool,
  page_range: Option<&str>,
  exclusions: Option<&ExcludeRegions>,
  text_separator: &str,
  paragraph_mode: ParagraphMode,
  strip_watermark: bool,
  watermark_keywords: &[String],
  single_pass: bool,
  run: &ConvertRun,
) -> Result<Option<ConvertResult>, PdfError> {
  let start = Instant::now();
  if run.cancelled() {
    return Ok(None);
  }

  let det = pdf_inspector::detect_pdf(path)?;
  let ext = extract_cache::cached_extraction_with(
    path,
    use_cache,
    text_separator,
    Some(det.page_count),
    single_pass,
    run.progress,
  )?;
  if run.cancelled() {
    return Ok(None);
  }

  let page_count = ext.page_markdowns.len() as u32;
  let target_pages = grid_rebuild::parse_page_range(page_range, page_count)
    .unwrap_or_else(|| (1..=page_count).collect());

  // Report the pages that truly need OCR (detection-flagged + image-only pages
  // whose extraction is empty), independent of the OCR toggle. Restricted to
  // the selected range so the status bar reflects what the conversion covers.
  let mut info = DetectResult::from(&det);
  let all_ocr = grid_rebuild::merge_ocr_pages(&info.pages_needing_ocr, &ext.page_markdowns);
  info.pages_needing_ocr = all_ocr
    .into_iter()
    .filter(|p| target_pages.contains(p))
    .collect();

  // A local-only conversion never runs OCR, so every page that needs it is
  // skipped - record them so the UI can surface them in the status bar.
  let skipped_pages = info.pages_needing_ocr.clone();

  // Watermark scan runs on the unfiltered cached items (docs/design/00023);
  // the cache itself is never mutated.
  let watermark_scan = watermark::scan(
    &ext.items,
    &WatermarkOptions {
      enabled: strip_watermark,
      keywords: watermark_keywords.to_vec(),
    },
  );
  let has_exclusions = exclusions.is_some_and(|spec| !spec.pages.is_empty());

  // Exclusions / watermark filtering are applied last: the OCR routing above is
  // decided from the unfiltered extraction, so a page emptied by a filter is
  // not mistaken for an image-only page that needs OCR.
  //
  // Only a filtered run materializes new page strings; the common path borrows
  // the cached markdowns instead of deep-cloning the whole document
  // (docs/design/00026 P0-2).
  let filtered = if has_exclusions || !watermark_scan.is_empty() {
    let tick_fn = |done: u32, total: u32| run.tick("rebuild", done, total);
    let tick: Option<&dyn Fn(u32, u32)> = if run.progress.is_some() {
      Some(&tick_fn)
    } else {
      None
    };
    Some(grid_rebuild::rebuild_pages_filtered(
      &ext.page_markdowns,
      &ext.line_meta,
      &ext.items,
      &ext.item_ranges,
      &ext.pages_with_tables,
      &ext.needs_ocr_flags,
      exclusions,
      &watermark_scan,
      text_separator,
      tick,
    ))
  } else {
    None
  };
  if run.cancelled() {
    return Ok(None);
  }
  let owned: Option<(Vec<String>, Vec<Vec<grid_rebuild::LineMeta>>)> =
    filtered.as_ref().map(|texts| {
      (
        texts.iter().map(|t| t.markdown.clone()).collect(),
        texts
          .iter()
          .map(|t| t.line_meta.clone().unwrap_or_default())
          .collect(),
      )
    });
  drop(filtered);
  let (pages, metas): (&[String], &[Vec<grid_rebuild::LineMeta>]) = match owned.as_ref() {
    Some((pages, metas)) => (pages.as_slice(), metas.as_slice()),
    None => (ext.page_markdowns.as_slice(), ext.line_meta.as_slice()),
  };

  // Paragraph policy: a pure post-process on the per-page markdowns.
  run.tick("paragraph", 0, 0);
  let paragraph_started = Instant::now();
  let page_markdowns = paragraph::apply(
    pages,
    Some(metas),
    &ext.pages_with_tables,
    &ext.pages_with_columns,
    paragraph_mode,
  );
  let markdown = grid_rebuild::rebuild_document_for_pages(&page_markdowns, &target_pages);
  let mut timings = ext.timings;
  timings.paragraph_ms = paragraph_started.elapsed().as_millis() as u64;
  if run.cancelled() {
    return Ok(None);
  }

  Ok(Some(ConvertResult {
    info,
    markdown,
    processing_time_ms: start.elapsed().as_millis() as u64,
    skipped_pages,
    failed_pages: Vec::new(),
    ocr_confidence: None,
    stage_timings: Some(timings),
  }))
}

/// Persist markdown content to an arbitrary user-chosen path.
pub fn export_markdown(path: &str, content: &str) -> Result<(), String> {
  std::fs::write(path, content).map_err(|e| e.to_string())
}
