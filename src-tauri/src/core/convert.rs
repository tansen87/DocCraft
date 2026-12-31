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
/// while each keeps its original document page number in its page marker.
///
/// `exclusions` removes the content of user-drawn rectangles from the output
/// (see [`grid_rebuild::rebuild_pages_filtered`]).
///
/// `text_separator` joins the text items on a rebuilt visual line - the app's
/// "文本连接符" setting, kept consistent with the OCR engine (see
/// [`grid_rebuild::rebuild_pages`]).
///
/// `paragraph_mode` decides how visual lines are joined into paragraphs after
/// the (possibly excluded) page markdowns are rebuilt - see
/// [`paragraph::apply`]. The policy runs on the cached line-per-visual-line
/// form, so switching it never re-decodes the document.
///
/// `include_page_markers` controls whether each page is prefixed with its
/// `<!-- Page N -->` comment.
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
  include_page_markers: bool,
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
  let scan_started = Instant::now();
  let watermark_scan = watermark::scan(
    &ext.items,
    &WatermarkOptions {
      enabled: strip_watermark,
      keywords: watermark_keywords.to_vec(),
    },
  );
  let watermark_ms = scan_started.elapsed().as_millis() as u64;
  let has_exclusions = exclusions.is_some_and(|spec| !spec.pages.is_empty());

  // Exclusions / watermark filtering are applied last: the OCR routing above is
  // decided from the unfiltered extraction, so a page emptied by a filter is
  // not mistaken for an image-only page that needs OCR.
  //
  // The filtered view borrows every untouched page from the cache; only the
  // pages that actually change allocate a new string (docs/design/00023 §性能).
  let filter_started = Instant::now();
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
      &ext.local_table_pages,
      &ext.needs_ocr_flags,
      exclusions,
      &watermark_scan,
      text_separator,
      tick,
    ))
  } else {
    None
  };
  let filter_ms = filter_started.elapsed().as_millis() as u64;
  if run.cancelled() {
    return Ok(None);
  }

  // Paragraph policy + document assembly: each target page is resolved to a
  // borrowed (unchanged) or owned (transformed) string and written straight
  // into one pre-sized output buffer - no intermediate full-document Vec or
  // full-markdown String clone (docs/design/00023 §性能).
  run.tick("paragraph", 0, 0);
  let paragraph_started = Instant::now();
  let mut markdown = String::new();
  let mut estimate = 0usize;
  for &page_no in &target_pages {
    let index = (page_no - 1) as usize;
    let src: &str = match filtered.as_ref().and_then(|pages| pages.get(index)) {
      Some(page) => page.markdown.as_ref(),
      None => ext
        .page_markdowns
        .get(index)
        .map(String::as_str)
        .unwrap_or(""),
    };
    estimate += src.len() + 32;
  }
  markdown.reserve(estimate);
  let mut first = true;
  for &page_no in &target_pages {
    let index = (page_no - 1) as usize;
    if index >= page_count as usize {
      continue;
    }
    let (src, meta): (&str, Option<&[grid_rebuild::LineMeta]>) = match filtered
      .as_ref()
      .and_then(|pages| pages.get(index))
    {
      Some(page) => (page.markdown.as_ref(), page.line_meta.as_deref()),
      None => (
        ext.page_markdowns[index].as_str(),
        ext.line_meta.get(index).map(Vec::as_slice),
      ),
    };
    let page_md = paragraph::apply_page(
      src,
      meta,
      page_no,
      &ext.pages_with_tables,
      &ext.pages_with_columns,
      paragraph_mode,
    );
    if !first {
      markdown.push_str("\n\n");
    }
    first = false;
    if include_page_markers {
      markdown.push_str(&crate::core::page_marker::page_marker(page_no));
      markdown.push_str("\n\n");
    }
    markdown.push_str(page_md.trim());
  }
  let mut timings = ext.timings;
  timings.watermark_ms = watermark_ms;
  timings.filter_ms = filter_ms;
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

#[cfg(test)]
mod bench {
  use super::*;

  /// Manual large-document benchmark: `DOCCRAFT_BENCH_PDF=<path> cargo test
  /// --lib bench_convert_file -- --ignored --nocapture`. Not part of the normal
  /// test run; kept so watermark / large-PDF performance can be re-measured.
  #[test]
  #[ignore = "manual benchmark, set DOCCRAFT_BENCH_PDF"]
  fn bench_convert_file() {
    let path = std::env::var("DOCCRAFT_BENCH_PDF").expect("set DOCCRAFT_BENCH_PDF");
    let strip = std::env::var("DOCCRAFT_BENCH_STRIP").map(|v| v != "0").unwrap_or(true);
    let started = Instant::now();
    let progress = |stage: &'static str, current: u32, total: u32| {
      eprintln!(
        "[bench] t={}ms stage={stage} {current}/{total}",
        started.elapsed().as_millis()
      );
    };
    let run = ConvertRun {
      cancel: None,
      progress: Some(&progress),
    };
    let res = convert_pdf(
      &path,
      false,
      None,
      None,
      "|",
      ParagraphMode::Guided,
      strip,
      &[],
      true,
      true,
      &run,
    )
    .expect("convert")
    .expect("not cancelled");
    if let Ok(out) = std::env::var("DOCCRAFT_BENCH_OUT") {
      std::fs::write(out, &res.markdown).expect("write markdown");
    }
    println!(
      "BENCH elapsed_ms={} md_bytes={} timings={:?}",
      started.elapsed().as_millis(),
      res.markdown.len(),
      res.stage_timings
    );
  }
}
