use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use pdf_inspector::extractor::ItemType;
use pdf_inspector::{PdfError, TextItem};

use crate::core::grid_rebuild;
use crate::core::grid_rebuild::LineMeta;
use crate::core::layout_probe;
use crate::models::StageTimings;

/// The reusable result of a full-document extraction.
#[derive(Debug, Clone)]
pub struct FullExtraction {
  /// Rebuilt markdown per page (1-indexed order), with visual line recovery.
  pub page_markdowns: Vec<String>,
  /// Per-page line geometry, parallel to `page_markdowns` (one [`LineMeta`]
  /// per non-empty output line; empty for pages whose markdown was not rebuilt
  /// from items, i.e. table pages / OCR pages). Feeds the paragraph-join
  /// policy (`core/paragraph.rs`) so switching the policy never re-decodes.
  pub line_meta: Vec<Vec<LineMeta>>,
  /// Per-page `needs_ocr` flags, in document order.
  pub needs_ocr_flags: Vec<bool>,
  /// 1-indexed pages where tables were detected.
  pub pages_with_tables: Vec<u32>,
  /// 1-indexed pages where multi-column layout was detected.
  pub pages_with_columns: Vec<u32>,
  /// 1-indexed table pages whose markdown was rebuilt locally from `items`
  /// (large-document fallback for pdf-inspector's O(pages × items) markdown
  /// pass). When watermarks / exclusions filter such a page it must be
  /// re-rendered item-level via [`grid_rebuild::lines_to_mixed_table_markdown`].
  pub local_table_pages: Vec<u32>,
  /// True if any page has tables or columns.
  pub is_complex: bool,
  /// Positioned text items used by line-draw table extraction. Sorted by page.
  pub items: Vec<TextItem>,
  /// Per-page `[start, end)` ranges into `items`, indexed by `page - 1`
  /// ([`grid_rebuild::page_ranges`]). Lets every per-page pass touch only its
  /// own items instead of scanning the whole document (docs/design/00026).
  pub item_ranges: Vec<(u32, u32)>,
}

impl FullExtraction {
  /// Rough in-memory footprint of the cached extraction, used by the cache
  /// budget (docs/design/00024 §5.5). Conservative but cheap: struct sizes plus
  /// the heap capacity of every owned string.
  pub fn approx_bytes(&self) -> usize {
    let mut bytes = 0usize;
    bytes += self.items.len() * std::mem::size_of::<TextItem>();
    for it in &self.items {
      bytes += it.text.capacity() + it.font.capacity() + it.font_tag.capacity();
    }
    for md in &self.page_markdowns {
      bytes += std::mem::size_of::<String>() + md.capacity();
    }
    for meta in &self.line_meta {
      bytes += std::mem::size_of::<Vec<LineMeta>>()
        + meta.capacity() * std::mem::size_of::<LineMeta>();
    }
    bytes += self.needs_ocr_flags.capacity();
    bytes += (self.pages_with_tables.capacity()
      + self.pages_with_columns.capacity()
      + self.local_table_pages.capacity())
      * std::mem::size_of::<u32>();
    bytes
  }
}

/// Floor of the retention budget: below one document's worth of items the cache
/// would evict on every conversion (docs/design/00024 §5.5).
pub const EXTRACT_CACHE_BUDGET_MIN_BYTES: usize = 128 * 1024 * 1024;
/// Ceiling of the retention budget: beyond this a single cached document starts
/// to crowd out the OCR engines and the webview (docs/design/00026 P1-7).
pub const EXTRACT_CACHE_BUDGET_MAX_BYTES: usize = 512 * 1024 * 1024;

/// Free physical memory, or `None` when the platform call is unavailable.
#[cfg(target_os = "windows")]
fn available_physical_bytes() -> Option<u64> {
  use windows_sys::Win32::System::SystemInformation::{MEMORYSTATUSEX, GlobalMemoryStatusEx};
  let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
  status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
  let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
  (ok != 0).then_some(status.ullAvailPhys)
}

#[cfg(target_os = "linux")]
fn available_physical_bytes() -> Option<u64> {
  let text = std::fs::read_to_string("/proc/meminfo").ok()?;
  let line = text.lines().find(|l| l.starts_with("MemAvailable:"))?;
  let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
  Some(kb * 1024)
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn available_physical_bytes() -> Option<u64> {
  None
}

/// Retention budget for one cached document: a quarter of the free physical
/// memory, clamped to [128 MB, 512 MB] (docs/design/00026 P1-7).
///
/// The old flat 128 MB cap meant a large document was never retained, so every
/// parameter change re-decoded the whole file.
pub fn cache_budget_bytes() -> usize {
  match available_physical_bytes() {
    Some(available) => ((available / 4) as usize)
      .clamp(EXTRACT_CACHE_BUDGET_MIN_BYTES, EXTRACT_CACHE_BUDGET_MAX_BYTES),
    None => EXTRACT_CACHE_BUDGET_MIN_BYTES,
  }
}

/// Bytes of the document the cache last refused (0 = nothing refused). Surfaced
/// so the UI can explain "this document is too large to cache, the next
/// conversion will parse it again".
static LAST_SKIPPED_BYTES: AtomicU64 = AtomicU64::new(0);

/// Why the last extraction was not retained, in user-facing form.
pub fn last_eviction_reason() -> Option<String> {
  let bytes = LAST_SKIPPED_BYTES.load(Ordering::SeqCst);
  if bytes == 0 {
    return None;
  }
  let budget = cache_budget_bytes();
  Some(format!(
    "{} MB exceeds the {} MB cache budget",
    bytes / (1024 * 1024),
    budget / (1024 * 1024)
  ))
}

/// Full-document extraction cache: a single slot holds the decoded document
/// for the currently open PDF.
///
/// Extraction (font `/ToUnicode` CMap + content-stream decoding) is the
/// dominant cost of a conversion, and the same document is decoded once by
/// detection and again by conversion. This cache makes a detect>convert
/// sequence decode the document a single time instead of twice. Switching
/// files evicts the previous document.
///
/// The cache is a single slot (matching the previous line-draw cache) to bound
/// memory to one full document. Entries are stored behind `Arc`, so callers
/// share the data instead of deep-cloning it, and the old entry is dropped
/// *before* extracting a different document so two full documents never
/// coexist during a file switch.
struct CacheEntry {
  path: String,
  separator: String,
  /// Whether the entry was produced with the single-pass path allowed
  /// (docs/design/00026 P1). Part of the key so toggling the setting re-extracts
  /// instead of serving a document decoded under different assumptions.
  single_pass: bool,
  extraction: Arc<FullExtraction>,
  /// Stage timings of the extraction that filled this slot, reported again for
  /// cache hits so a conversion always carries a timing breakdown.
  timings: StageTimings,
}

static CACHE: Mutex<Option<CacheEntry>> = Mutex::new(None);

/// Bumped by [`clear`] / [`release`]; an in-flight extraction only writes its
/// result back to the cache when the generation it started under still holds.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Whether the extraction fits the retention budget (docs/design/00026 P1-7).
fn cacheable(extraction: &FullExtraction) -> bool {
  extraction.approx_bytes() <= cache_budget_bytes()
}

/// Drop the cached extraction (whatever file it belongs to) and invalidate any
/// in-flight extraction so its result is not written back. Idempotent.
pub fn clear() {
  GENERATION.fetch_add(1, Ordering::SeqCst);
  // Take the old entry out and drop it outside the lock.
  let old = CACHE.lock().unwrap_or_else(|e| e.into_inner()).take();
  drop(old);
}

/// Drop the cached extraction when it belongs to `path` (or unconditionally
/// when `path` is `None`). Called when the frontend deletes / closes a file so
/// the document's memory is released immediately instead of waiting for the
/// next extraction.
pub fn release(path: Option<&str>) {
  let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
  let matched = match (guard.as_ref(), path) {
    (Some(entry), Some(p)) => entry.path == p,
    (_, None) => true,
    _ => false,
  };
  if matched {
    GENERATION.fetch_add(1, Ordering::SeqCst);
    let old = guard.take();
    drop(guard);
    drop(old);
  }
}

/// Return the full-document extraction for `path`. The first call per file
/// decodes the whole document and populates the cache; later calls return a
/// shared `Arc` clone (no deep copy). When `use_cache` is `false` the cache is
/// neither read nor written, so callers that opted out of caching re-extract
/// every time.
///
/// `separator` (the "text separator" setting) is baked into the per-page
/// markdown, so the cache is keyed by path + separator: a change of separator
/// re-extracts the document instead of serving stale joins.
/// Convenience wrapper for callers that want the default behaviour: no known
/// page count, legacy two-pass output, no progress callback.
#[allow(dead_code)]
pub fn cached_extraction(
  path: &str,
  use_cache: bool,
  separator: &str,
) -> Result<Extraction, PdfError> {
  cached_extraction_with(path, use_cache, separator, None, false, None)
}

/// [`cached_extraction`] with the single-pass switch, a known page count (from
/// detection, so the extra decode is not needed) and an optional stage progress
/// callback `(stage, current_pages, total_pages)`; the stage name is one of
/// `read`, `items`, `markdown`, `rebuild` (docs/design/00026 P0-3 / P1).
pub fn cached_extraction_with(
  path: &str,
  use_cache: bool,
  separator: &str,
  page_count: Option<u32>,
  single_pass: bool,
  progress: Option<&dyn Fn(&'static str, u32, u32)>,
) -> Result<Extraction, PdfError> {
  if !use_cache {
    let (data, timings) = extract_fresh(path, separator, page_count, single_pass, progress)?;
    return Ok(Extraction {
      data: Arc::new(data),
      timings,
    });
  }

  let generation = GENERATION.load(Ordering::SeqCst);

  // 1) Hit: share the existing Arc (zero copy).
  {
    let guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.as_ref() {
      if entry.path == path && entry.separator == separator && entry.single_pass == single_pass {
        let mut timings = entry.timings;
        timings.cached = true;
        return Ok(Extraction {
          data: Arc::clone(&entry.extraction),
          timings,
        });
      }
    }
  }

  // 2) Miss: release the previous document BEFORE decoding the new one so the
  //    old and new full extractions never coexist (docs/design/00024 §5.1).
  let old = CACHE.lock().unwrap_or_else(|e| e.into_inner()).take();
  drop(old);

  // 3) Decode outside the lock so concurrent batch jobs are not serialized.
  let (extraction, timings) = extract_fresh(path, separator, page_count, single_pass, progress)?;
  let extraction = Arc::new(extraction);

  // 4) Only publish when nothing cleared/released the cache meanwhile and the
  //    document fits the retention budget.
  let fits = cacheable(&extraction);
  LAST_SKIPPED_BYTES.store(
    if fits { 0 } else { extraction.approx_bytes() as u64 },
    Ordering::SeqCst,
  );
  if fits && GENERATION.load(Ordering::SeqCst) == generation {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if GENERATION.load(Ordering::SeqCst) == generation {
      let previous = guard.take();
      *guard = Some(CacheEntry {
        path: path.to_string(),
        separator: separator.to_string(),
        single_pass,
        extraction: Arc::clone(&extraction),
        timings,
      });
      drop(guard);
      drop(previous);
    }
  }
  Ok(Extraction {
    data: extraction,
    timings,
  })
}

/// A decoded document plus the stage timings of the decode behind it.
pub struct Extraction {
  pub data: Arc<FullExtraction>,
  pub timings: StageTimings,
}

impl std::ops::Deref for Extraction {
  type Target = FullExtraction;
  fn deref(&self) -> &FullExtraction {
    &self.data
  }
}

/// Shared handle to the cached extraction for `path` without decoding
/// anything. Used by the draw-table pipeline; no deep copy of `items`.
pub fn peek_extraction(path: &str) -> Option<Arc<FullExtraction>> {
  let guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
  guard
    .as_ref()
    .filter(|entry| entry.path == path)
    .map(|entry| Arc::clone(&entry.extraction))
}

/// Large-document guard for pdf-inspector's O(selected pages × items) table
/// markdown fallback: past either limit, table pages are rebuilt locally from
/// the already extracted items (see docs/design/00023 §11.4).
const LOCAL_TABLE_WORK_LIMIT: usize = 8_000_000;
const LOCAL_TABLE_ITEM_LIMIT: usize = 300_000;

/// File bytes for one extraction: a read-only memory map when available, or a
/// heap buffer as fallback. The map is dropped when `extract_fresh` returns.
enum PdfBytes {
  Mapped(memmap2::Mmap),
  Owned(Vec<u8>),
}

impl PdfBytes {
  fn as_slice(&self) -> &[u8] {
    match self {
      PdfBytes::Mapped(map) => map,
      PdfBytes::Owned(bytes) => bytes,
    }
  }
}

fn read_pdf_bytes(path: &str) -> Result<PdfBytes, PdfError> {
  match std::fs::File::open(path) {
    // SAFETY: the mapping is read-only and stays alive for the whole
    // extraction; pdf-inspector only reads from the slice.
    Ok(file) => match unsafe { memmap2::Mmap::map(&file) } {
      Ok(map) => Ok(PdfBytes::Mapped(map)),
      Err(_) => Ok(PdfBytes::Owned(std::fs::read(path)?)),
    },
    Err(error) => Err(error.into()),
  }
}

/// Decode the document and rebuild every page, recording per-stage timings so a
/// slow document can be diagnosed without a profiler (docs/design/00026 P0-3).
///
/// With `single_pass` on (docs/design/00026 P1) the expensive upstream markdown
/// pass only runs for the pages that cannot be reproduced from items: table
/// pages and pages whose text decodes to garbage. A plain prose document
/// therefore decodes exactly once instead of twice; a document with no such
/// pages never runs the markdown pass at all.
///
/// `items` is sorted by page here, which is what makes `item_ranges` (and thus
/// every per-page pass) a plain slice instead of a document-wide scan.
fn extract_fresh(
  path: &str,
  separator: &str,
  page_count: Option<u32>,
  single_pass: bool,
  progress: Option<&dyn Fn(&'static str, u32, u32)>,
) -> Result<(FullExtraction, StageTimings), PdfError> {
  let mut timings = StageTimings::default();
  let tick = |stage: &'static str| {
    if let Some(progress) = progress {
      progress(stage, 0, 0);
    }
  };

  // Map the file once (falling back to a heap read when mapping fails, e.g.
  // on a filesystem without mmap support) and hand the same bytes to every
  // pdf-inspector pass. Mapping avoids an extra 100 MB+ heap copy of a large
  // PDF living next to the decoded items (docs/design/00023 §性能).
  let started = Instant::now();
  let mapped = read_pdf_bytes(path)?;
  let buffer: &[u8] = mapped.as_slice();
  timings.read_ms = started.elapsed().as_millis() as u64;

  tick("items");
  let started = Instant::now();
  let mut items = pdf_inspector::extract_text_with_positions_mem(buffer)?;
  items.sort_by_key(|it| it.page);
  timings.items_ms = started.elapsed().as_millis() as u64;

  let page_count = match page_count {
    Some(count) if count > 0 => count,
    // No page count from detection: the detector only scans content, which is
    // far cheaper than a full extraction, and items alone cannot see trailing
    // blank pages.
    _ => pdf_inspector::detect_pdf_mem(buffer)
      .map(|det| det.page_count)
      .unwrap_or_else(|_| items.iter().map(|it| it.page).max().unwrap_or(0)),
  };
  let ranges = grid_rebuild::page_ranges(&items, page_count);

  // Pages whose upstream markdown must be kept verbatim (tables, garbled text)
  // and pages whose paragraph joining must respect column boundaries. One
  // sharded pass over the items yields both (docs/design/00026 P2-10).
  let signals = layout_probe::analyze(&items, &ranges, page_count);
  // Table pages normally borrow pdf-inspector's own markdown so GFM output is
  // identical to the legacy path. That call re-decodes the whole document and
  // scans every item once per selected page (O(selected pages × items)), so on
  // large documents it becomes the dominant cost. Past these thresholds the
  // table pages are rebuilt locally from the already extracted items instead
  // (same fallback idea as exclusion-filtered table pages).
  let table_pages: Vec<u32> = if single_pass {
    signals
      .iter()
      .enumerate()
      .filter(|(_, signal)| signal.table)
      .map(|(index, _)| index as u32 + 1)
      .collect()
  } else {
    Vec::new()
  };
  let garbled_pages: Vec<u32> = if single_pass {
    signals
      .iter()
      .enumerate()
      .filter(|(_, signal)| signal.garbled)
      .map(|(index, _)| index as u32 + 1)
      .collect()
  } else {
    Vec::new()
  };
  let local_table_fallback = single_pass
    && !table_pages.is_empty()
    && (table_pages.len().saturating_mul(items.len()) >= LOCAL_TABLE_WORK_LIMIT
      || items.len() >= LOCAL_TABLE_ITEM_LIMIT);
  let mut upstream_pages: Vec<u32> = if single_pass {
    garbled_pages
      .iter()
      .chain(table_pages.iter().filter(|_| !local_table_fallback))
      .copied()
      .collect()
  } else {
    Vec::new()
  };
  upstream_pages.sort_unstable();
  upstream_pages.dedup();
  let column_pages: Vec<u32> = signals
    .iter()
    .enumerate()
    .filter(|(_, signal)| signal.columns)
    .map(|(index, _)| index as u32 + 1)
    .collect();

  if single_pass {
    tick("rebuild");
    let rebuild_started = Instant::now();
    let rebuilt = grid_rebuild::rebuild_document_from_items(&items, &ranges, page_count, separator);
    timings.rebuild_ms = rebuild_started.elapsed().as_millis() as u64;
    let mut markdowns = rebuilt.markdowns;
    let mut line_meta = rebuilt.line_meta;
    let mut needs_ocr_flags = rebuilt.needs_ocr_flags;
    let mut pages_with_tables = if local_table_fallback {
      table_pages.clone()
    } else {
      Vec::new()
    };
    let mut pages_with_columns = column_pages;

    if local_table_fallback {
      // Rebuild table pages from their own item slice (linear, no second
      // decode). Text-level watermark stripping happens later in the
      // conversion filter, exactly like table pages kept from upstream.
      tick("rebuild");
      for &page_no in &table_pages {
        let index = (page_no - 1) as usize;
        if index >= markdowns.len() {
          continue;
        }
        let (start, end) = ranges.get(index).copied().unwrap_or((0, 0));
        let slice = items
          .get(start as usize..end as usize)
          .unwrap_or(&[]);
        let page_items: Vec<&TextItem> = slice
          .iter()
          .filter(|it| {
            matches!(it.item_type, ItemType::Text | ItemType::FormField)
              && !it.text.trim().is_empty()
          })
          .collect();
        markdowns[index] = grid_rebuild::lines_to_mixed_table_markdown(&page_items, separator);
        line_meta[index] = Vec::new();
      }
    }

    if !upstream_pages.is_empty() {
      // Only the pages that need pdf-inspector's own markdown are handed to it;
      // the page filter keeps the content streams of every other page out of
      // this (much cheaper) second decode.
      tick("markdown");
      let markdown_started = Instant::now();
      let zero_based: Vec<u32> = upstream_pages.iter().map(|page| page - 1).collect();
      let upstream = pdf_inspector::extract_pages_markdown_mem(buffer, Some(&zero_based))?;
      timings.markdown_ms = markdown_started.elapsed().as_millis() as u64;
      for page in &upstream.pages {
        let index = page.page as usize;
        if index >= markdowns.len() {
          continue;
        }
        markdowns[index] = page.markdown.clone();
        line_meta[index] = Vec::new();
        needs_ocr_flags[index] = page.needs_ocr;
      }
      pages_with_tables = upstream.pages_with_tables;
      pages_with_columns.extend(upstream.pages_with_columns);
    }
    pages_with_columns.sort_unstable();
    pages_with_columns.dedup();
    let is_complex = !pages_with_tables.is_empty() || !pages_with_columns.is_empty();
    return Ok((
      FullExtraction {
        page_markdowns: markdowns,
        line_meta,
        needs_ocr_flags,
        pages_with_tables,
        pages_with_columns,
        local_table_pages: if local_table_fallback {
          table_pages
        } else {
          Vec::new()
        },
        is_complex,
        items,
        item_ranges: ranges,
      },
      timings,
    ));
  }

  // Legacy two-pass path: full per-page markdown, then per-page rebuild. Kept
  // as the exact-output fallback (`singlePassExtraction` off).
  tick("markdown");
  let started = Instant::now();
  let pages = pdf_inspector::extract_pages_markdown_mem(buffer, None)?;
  timings.markdown_ms = started.elapsed().as_millis() as u64;

  tick("rebuild");
  let started = Instant::now();
  let page_texts = grid_rebuild::rebuild_pages(
    &pages.pages,
    &items,
    &ranges,
    &pages.pages_with_tables,
    separator,
  );
  timings.rebuild_ms = started.elapsed().as_millis() as u64;

  let mut page_markdowns = Vec::with_capacity(page_texts.len());
  let mut line_meta = Vec::with_capacity(page_texts.len());
  for text in page_texts {
    page_markdowns.push(text.markdown);
    line_meta.push(text.line_meta.unwrap_or_default());
  }
  Ok((
    FullExtraction {
      page_markdowns,
      line_meta,
      needs_ocr_flags: pages.pages.iter().map(|p| p.needs_ocr).collect(),
      pages_with_tables: pages.pages_with_tables,
      pages_with_columns: pages.pages_with_columns,
      local_table_pages: Vec::new(),
      is_complex: pages.is_complex,
      items,
      item_ranges: ranges,
    },
    timings,
  ))
}

#[cfg(test)]
mod tests {
  use super::*;
  use pdf_inspector::extractor::ItemType;

  fn item(text: &str) -> TextItem {
    TextItem {
      text: text.to_string(),
      x: 0.0,
      y: 0.0,
      width: 10.0,
      height: 12.0,
      font: "F".to_string(),
      font_tag: "F1".to_string(),
      legacy_symbol_rewrite: false,
      font_size: 12.0,
      page: 1,
      is_bold: false,
      is_italic: false,
      font_weight: None,
      bold_source: None,
      fixed_pitch: None,
      fill_color: None,
      stroke_color: None,
      render_mode: None,
      is_underline: false,
      is_strikeout: false,
      rotation: 0.0,
      advance_known: false,
      layout_strikeout: false,
      item_type: ItemType::Text,
      mcid: None,
      baseline_shift: 0.0,
    }
  }

  fn extraction() -> Arc<FullExtraction> {
    Arc::new(FullExtraction {
      page_markdowns: vec!["hello".to_string()],
      line_meta: vec![Vec::new()],
      needs_ocr_flags: vec![false],
      pages_with_tables: Vec::new(),
      pages_with_columns: Vec::new(),
      local_table_pages: Vec::new(),
      is_complex: false,
      items: vec![item("hello")],
      item_ranges: vec![(0, 1)],
    })
  }

  /// Serialize cache-mutating tests: the cache is process-global.
  static TEST_LOCK: Mutex<()> = Mutex::new(());

  #[test]
  fn release_only_drops_the_matching_document() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear();
    *CACHE.lock().unwrap() = Some(CacheEntry {
      path: "/a.pdf".to_string(),
      separator: " ".to_string(),
      single_pass: false,
      extraction: extraction(),
      timings: StageTimings::default(),
    });
    release(Some("/b.pdf"));
    assert!(peek_extraction("/a.pdf").is_some());
    release(Some("/a.pdf"));
    assert!(peek_extraction("/a.pdf").is_none());
  }

  #[test]
  fn clear_drops_everything_and_bumps_generation() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear();
    let gen_before = GENERATION.load(Ordering::SeqCst);
    *CACHE.lock().unwrap() = Some(CacheEntry {
      path: "/a.pdf".to_string(),
      separator: " ".to_string(),
      single_pass: false,
      extraction: extraction(),
      timings: StageTimings::default(),
    });
    clear();
    assert!(peek_extraction("/a.pdf").is_none());
    assert_eq!(GENERATION.load(Ordering::SeqCst), gen_before + 1);
  }

  #[test]
  fn approx_bytes_counts_items_and_markdown() {
    let ext = extraction();
    let bytes = ext.approx_bytes();
    assert!(bytes >= std::mem::size_of::<TextItem>());
    assert!(bytes >= "hello".len());
  }

  #[test]
  fn cache_budget_stays_inside_its_bounds() {
    let budget = cache_budget_bytes();
    assert!(budget >= EXTRACT_CACHE_BUDGET_MIN_BYTES);
    assert!(budget <= EXTRACT_CACHE_BUDGET_MAX_BYTES);
  }
}