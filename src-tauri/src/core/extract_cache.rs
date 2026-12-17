use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pdf_inspector::{PdfError, TextItem};

use crate::core::grid_rebuild;
use crate::core::grid_rebuild::LineMeta;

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
  /// Per-page `needs_ocr` flags from pdf-inspector, in document order.
  pub needs_ocr_flags: Vec<bool>,
  /// 1-indexed pages where tables were detected.
  pub pages_with_tables: Vec<u32>,
  /// 1-indexed pages where multi-column layout was detected.
  pub pages_with_columns: Vec<u32>,
  /// True if any page has tables or columns.
  pub is_complex: bool,
  /// Positioned text items used by line-draw table extraction.
  pub items: Vec<TextItem>,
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
    bytes += (self.pages_with_tables.capacity() + self.pages_with_columns.capacity())
      * std::mem::size_of::<u32>();
    bytes
  }
}

/// Extractions larger than this are still usable for the current operation but
/// are not retained in the single cache slot (docs/design/00024 §5.5).
pub const EXTRACT_CACHE_BUDGET_BYTES: usize = 128 * 1024 * 1024;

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
  extraction: Arc<FullExtraction>,
}

static CACHE: Mutex<Option<CacheEntry>> = Mutex::new(None);

/// Bumped by [`clear`] / [`release`]; an in-flight extraction only writes its
/// result back to the cache when the generation it started under still holds.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Whether the extraction fits the retention budget (docs/design/00024 §5.5).
fn cacheable(extraction: &FullExtraction) -> bool {
  extraction.approx_bytes() <= EXTRACT_CACHE_BUDGET_BYTES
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
pub fn cached_extraction(
  path: &str,
  use_cache: bool,
  separator: &str,
) -> Result<Arc<FullExtraction>, PdfError> {
  if !use_cache {
    return extract_fresh(path, separator).map(Arc::new);
  }

  let generation = GENERATION.load(Ordering::SeqCst);

  // 1) Hit: share the existing Arc (zero copy).
  {
    let guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.as_ref() {
      if entry.path == path && entry.separator == separator {
        return Ok(Arc::clone(&entry.extraction));
      }
    }
  }

  // 2) Miss: release the previous document BEFORE decoding the new one so the
  //    old and new full extractions never coexist (docs/design/00024 §5.1).
  let old = CACHE.lock().unwrap_or_else(|e| e.into_inner()).take();
  drop(old);

  // 3) Decode outside the lock so concurrent batch jobs are not serialized.
  let extraction = Arc::new(extract_fresh(path, separator)?);

  // 4) Only publish when nothing cleared/released the cache meanwhile and the
  //    document fits the retention budget.
  if cacheable(&extraction) && GENERATION.load(Ordering::SeqCst) == generation {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if GENERATION.load(Ordering::SeqCst) == generation {
      let previous = guard.take();
      *guard = Some(CacheEntry {
        path: path.to_string(),
        separator: separator.to_string(),
        extraction: Arc::clone(&extraction),
      });
      drop(guard);
      drop(previous);
    }
  }
  Ok(extraction)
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

fn extract_fresh(path: &str, separator: &str) -> Result<FullExtraction, PdfError> {
  // Read the file once and hand the same buffer to both pdf-inspector passes
  // (instead of letting each pass load its own copy of the whole document).
  let buffer = std::fs::read(path)?;
  let pages = pdf_inspector::extract_pages_markdown_mem(&buffer, None)?;
  let items = pdf_inspector::extract_text_with_positions_mem(&buffer)?;
  let page_texts =
    grid_rebuild::rebuild_pages(&pages.pages, &items, &pages.pages_with_tables, separator);
  let mut page_markdowns = Vec::with_capacity(page_texts.len());
  let mut line_meta = Vec::with_capacity(page_texts.len());
  for text in page_texts {
    page_markdowns.push(text.markdown);
    line_meta.push(text.line_meta.unwrap_or_default());
  }
  Ok(FullExtraction {
    page_markdowns,
    line_meta,
    needs_ocr_flags: pages.pages.iter().map(|p| p.needs_ocr).collect(),
    pages_with_tables: pages.pages_with_tables,
    pages_with_columns: pages.pages_with_columns,
    is_complex: pages.is_complex,
    items,
  })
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
      is_complex: false,
      items: vec![item("hello")],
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
      extraction: extraction(),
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
      extraction: extraction(),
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
}