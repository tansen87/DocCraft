//! Fallback layout reconstruction for PDFs where pdf-inspector merges a
//! borderless grid into a single paragraph.
//!
//! pdf-inspector only emits a GFM table when its own heuristic finds enough
//! evidence of a table. When it does not, every visual line inside a paragraph
//! is joined with a space and the whole page collapses into one long line.
//! This module re-groups the positioned [`TextItem`]s back into visual lines.

use pdf_inspector::TextItem;
use pdf_inspector::extractor::ItemType;

use crate::core::region_exclude;
use crate::core::watermark::{self, WatermarkScan};
use crate::models::ExcludeRegions;

/// Geometry of one rebuilt visual line, captured while grouping the positioned
/// items. Consumed by the paragraph-join policy (`core/paragraph.rs`) to tell
/// soft line breaks (same paragraph) apart from hard ones (paragraph boundary,
/// heading, list item, ...). Coordinates are PDF user space (origin bottom-left).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineMeta {
  /// Vertical position of the line (PDF user-space y).
  pub y: f32,
  /// Font size in points, used to estimate the line height.
  pub font_size: f32,
  /// Leftmost x of the line's items.
  pub x0: f32,
  /// Rightmost edge (max item x + width).
  pub x1: f32,
}

/// The rebuilt markdown of one page plus the per-line geometry it was built
/// from. `line_meta` is `Some` only for pages whose markdown was reconstructed
/// from positioned items (one entry per non-empty output line, aligned 1:1
/// with `markdown.lines()`); table pages, OCR pages and empty pages keep their
/// original markdown and carry `None` (no reliable geometry).
#[derive(Debug, Clone)]
pub struct PageText {
  pub markdown: String,
  pub line_meta: Option<Vec<LineMeta>>,
}

impl PageText {
  /// A page whose markdown was not rebuilt from items (tables / OCR / empty).
  pub fn untouched(markdown: String) -> Self {
    Self {
      markdown,
      line_meta: None,
    }
  }
}

/// Per-page `[start, end)` ranges into a **page-sorted** item slice, indexed by
/// `page - 1` (docs/design/00026 P0-1).
///
/// Rebuilding one page at a time used to scan every item for each page
/// (O(pages × items)); with this index each page only touches its own slice.
/// `items` must be sorted by `page` (stable); pages with no items get an empty
/// range.
pub fn page_ranges(items: &[TextItem], page_count: u32) -> Vec<(u32, u32)> {
  let mut ranges = vec![(0u32, 0u32); page_count as usize];
  let len = ranges.len();
  let mut current: u32 = 0;
  let mut start: usize = 0;
  for (i, it) in items.iter().enumerate() {
    if it.page != current {
      if current != 0 && (current as usize) <= len {
        ranges[(current - 1) as usize] = (start as u32, i as u32);
      }
      current = it.page;
      start = i;
    }
  }
  if current != 0 && (current as usize) <= len {
    ranges[(current - 1) as usize] = (start as u32, items.len() as u32);
  }
  ranges
}

/// The items belonging to `page_no` (empty slice when the page has none).
fn page_slice<'a>(items: &'a [TextItem], ranges: &[(u32, u32)], page_no: u32) -> &'a [TextItem] {
  ranges
    .get(page_no.saturating_sub(1) as usize)
    .map(|&(start, end)| {
      let (start, end) = (start as usize, end as usize);
      items.get(start..end).unwrap_or(&[])
    })
    .unwrap_or(&[])
}

/// Rebuild the document markdown page by page, keeping every visual line on
/// its own line, returning one [`PageText`] per page (in document order).
///
/// * Pages that pdf-inspector already classified as containing a table
///   (`pages_with_tables`) or that need OCR are left untouched.
/// * Every other page is rebuilt: each visual line is kept on its own line
///   and its geometry is captured in [`PageText::line_meta`].
///
/// `ranges` is the [`page_ranges`] index of `items`, so each page scans only its
/// own items instead of the whole document.
///
/// `separator` joins the text items that share a visual line (the app's
/// "text separator" setting, e.g. `"|"` for column layouts); an empty value
/// falls back to a single space so words never get glued together.
pub fn rebuild_pages(
  pages: &[pdf_inspector::PageMarkdown],
  items: &[TextItem],
  ranges: &[(u32, u32)],
  pages_with_tables: &[u32],
  separator: &str,
) -> Vec<PageText> {
  let mut parts = Vec::with_capacity(pages.len());
  for page in pages {
    let page_no = page.page + 1;
    let has_table = pages_with_tables.contains(&page_no);
    let page_items: Vec<&TextItem> = page_slice(items, ranges, page_no)
      .iter()
      .filter(|it| {
        matches!(it.item_type, ItemType::Text | ItemType::FormField)
          && !it.text.trim().is_empty()
      })
      .collect();

    let text = if has_table || page.needs_ocr || page_items.is_empty() {
      PageText::untouched(page.markdown.clone())
    } else {
      let (markdown, meta) = lines_to_markdown_with_meta(&page_items, separator);
      PageText {
        markdown,
        line_meta: Some(meta),
      }
    };
    parts.push(text);
  }
  parts
}

/// Borrowed counterpart of [`PageText`] returned by [`rebuild_pages_filtered`]:
/// pages untouched by any filter borrow the cached markdown / geometry
/// directly so a watermark-filtered conversion never deep-copies the whole
/// document (docs/design/00023 §性能).
#[derive(Debug, Clone)]
pub struct PageTextRef<'a> {
  pub markdown: std::borrow::Cow<'a, str>,
  pub line_meta: Option<std::borrow::Cow<'a, [LineMeta]>>,
}

/// One surviving text item: borrowed from the cached extraction, or produced
/// locally by splitting an item around an exclusion rect.
enum KeptItem<'a> {
  Borrowed(&'a TextItem),
  Owned(TextItem),
}

impl KeptItem<'_> {
  fn as_item(&self) -> &TextItem {
    match self {
      KeptItem::Borrowed(it) => it,
      KeptItem::Owned(it) => it,
    }
  }
}

/// Unified filtered rebuild: optional exclusion regions (00010) plus detected
/// watermark items (00023).
///
/// * `scan.drop_indices` drops whole items judged to be watermarks.
/// * Exclusion rects drop (or character-split, see
///   [`region_exclude::hits_item`]) the items they intersect.
///
/// Nothing is cloned up front: watermark-dropped indices are skipped straight
/// from the page slice (`ranges`, a [`page_ranges`] index over `items`) and
/// exclusion rects are evaluated per item on the affected pages only. Pages
/// untouched by either filter borrow their cached markdown and geometry
/// verbatim through [`PageTextRef`], so a filtered conversion allocates only
/// the pages that actually change.
///
/// Pages flagged `needs_ocr` always keep their markdown - their content comes
/// from the page image.
/// `tick` is an optional `(done_pages, total_pages)` progress callback.
pub fn rebuild_pages_filtered<'a>(
  page_markdowns: &'a [String],
  line_meta: &'a [Vec<LineMeta>],
  items: &'a [TextItem],
  ranges: &[(u32, u32)],
  pages_with_tables: &[u32],
  local_table_pages: &[u32],
  needs_ocr_flags: &[bool],
  exclusions: Option<&ExcludeRegions>,
  scan: &WatermarkScan,
  separator: &str,
  tick: Option<&dyn Fn(u32, u32)>,
) -> Vec<PageTextRef<'a>> {
  let page_count = page_markdowns.len() as u32;
  let filters = exclusions
    .map(|spec| region_exclude::page_filters(spec, page_count))
    .unwrap_or_default();
  let wm_pages: std::collections::HashSet<u32> = scan.pages.iter().copied().collect();
  let mut parts = Vec::with_capacity(page_markdowns.len());
  for (i, markdown) in page_markdowns.iter().enumerate() {
    let page_no = (i + 1) as u32;
    if let Some(tick) = tick {
      if i % 32 == 0 {
        tick(i as u32, page_count);
      }
    }
    let has_table = pages_with_tables.contains(&page_no);
    let is_local_table = local_table_pages.contains(&page_no);
    let needs_ocr = needs_ocr_flags.get(i).copied().unwrap_or(false);
    let excluded = filters.get(&page_no).is_some_and(|r| !r.is_empty());
    let watermark_hit = wm_pages.contains(&page_no);
    let untouched = !excluded && !watermark_hit;

    if untouched || needs_ocr {
      // Untouched page: byte-identical to the cached extraction, borrowed.
      // `needs_ocr` pages carry their cached markdown and geometry too.
      let meta: &[LineMeta] = line_meta.get(i).map(Vec::as_slice).unwrap_or(&[]);
      parts.push(PageTextRef {
        markdown: std::borrow::Cow::Borrowed(markdown.as_str()),
        line_meta: (!meta.is_empty()).then_some(std::borrow::Cow::Borrowed(meta)),
      });
      continue;
    }

    if has_table && !excluded && !is_local_table {
      // Watermark-only hit on a table page: keep pdf-inspector's GFM table and
      // strip the detected strings out of its cells / rows.
      parts.push(PageTextRef {
        markdown: std::borrow::Cow::Owned(watermark::strip_markdown(markdown, &scan.texts)),
        line_meta: None,
      });
      continue;
    }

    // Filtered rebuild of this page from its own slice only.
    let (start, _) = ranges
      .get(page_no.saturating_sub(1) as usize)
      .copied()
      .unwrap_or((0, 0));
    let rects: &[crate::models::RegionRect] = filters
      .get(&page_no)
      .map(Vec::as_slice)
      .unwrap_or(&[]);
    let slice = page_slice(items, ranges, page_no);
    let mut kept: Vec<KeptItem<'_>> = Vec::with_capacity(slice.len());
    for (offset, it) in slice.iter().enumerate() {
      if scan.drop_indices.contains(&(start as usize + offset)) {
        continue;
      }
      if !rects.is_empty() && region_exclude::hits_item(rects, it) {
        for piece in region_exclude::split_outside(rects, it) {
          kept.push(KeptItem::Owned(piece));
        }
      } else {
        kept.push(KeptItem::Borrowed(it));
      }
    }
    let page_items: Vec<&TextItem> = kept
      .iter()
      .map(KeptItem::as_item)
      .filter(|it| {
        matches!(it.item_type, ItemType::Text | ItemType::FormField)
          && !it.text.trim().is_empty()
      })
      .collect();

    if has_table {
      if is_local_table {
        // Page markdown was produced locally from `items` (large-document
        // fallback): re-render the filtered items as the same mixed
        // paragraphs + GFM table, then text-strip watermark strings that were
        // embedded in table cells (not item-droppable).
        let mut rebuilt = lines_to_mixed_table_markdown(&page_items, separator);
        if watermark_hit {
          rebuilt = watermark::strip_markdown(&rebuilt, &scan.texts);
        }
        parts.push(PageTextRef {
          markdown: std::borrow::Cow::Owned(rebuilt),
          line_meta: None,
        });
      } else {
        // The excluded items are already gone from `page_items`.
        parts.push(PageTextRef {
          markdown: std::borrow::Cow::Owned(lines_to_table_markdown(&page_items)),
          line_meta: None,
        });
      }
    } else {
      let (markdown, meta) = lines_to_markdown_with_meta(&page_items, separator);
      parts.push(PageTextRef {
        markdown: std::borrow::Cow::Owned(markdown),
        line_meta: Some(std::borrow::Cow::Owned(meta)),
      });
    }
  }
  if let Some(tick) = tick {
    tick(page_count, page_count);
  }
  parts
}

/// Whole-document rebuild produced from positioned items only - no per-page
/// markdown pass (docs/design/00026 P1).
#[derive(Debug, Default)]
pub struct ItemOnlyRebuild {
  pub markdowns: Vec<String>,
  pub line_meta: Vec<Vec<LineMeta>>,
  pub needs_ocr_flags: Vec<bool>,
}

/// Rebuild every page from items alone.
///
/// Text pages go through the same [`lines_to_markdown_with_meta`] the cached
/// path uses, so their output is identical. Pages without a text layer carry
/// pdf-inspector's `![Image: …](image)` placeholders and are flagged
/// `needs_ocr`, matching what the upstream markdown pass produces for them.
pub fn rebuild_document_from_items(
  items: &[TextItem],
  ranges: &[(u32, u32)],
  page_count: u32,
  separator: &str,
) -> ItemOnlyRebuild {
  // Pages are independent pure-CPU work once the items are in memory, so the
  // rebuild shards across threads and is reassembled in page order
  // (docs/design/00026 P2-10).
  let pages: Vec<(String, Vec<LineMeta>, bool)> =
    crate::core::par::map_pages(page_count, |page_no| {
      let slice = page_slice(items, ranges, page_no);
      let page_items: Vec<&TextItem> = slice
        .iter()
        .filter(|it| {
          matches!(it.item_type, ItemType::Text | ItemType::FormField)
            && !it.text.trim().is_empty()
        })
        .collect();
      if page_items.is_empty() {
        return (
          crate::core::layout_probe::image_placeholder_markdown(slice),
          Vec::new(),
          true,
        );
      }
      let (markdown, meta) = lines_to_markdown_with_meta(&page_items, separator);
      (markdown, meta, false)
    });

  let mut out = ItemOnlyRebuild {
    markdowns: Vec::with_capacity(pages.len()),
    line_meta: Vec::with_capacity(pages.len()),
    needs_ocr_flags: Vec::with_capacity(pages.len()),
  };
  for (markdown, meta, needs_ocr) in pages {
    out.markdowns.push(markdown);
    out.line_meta.push(meta);
    out.needs_ocr_flags.push(needs_ocr);
  }
  out
}

/// Pages that truly need OCR: detection-flagged pages plus any page whose
/// rebuilt markdown is empty (image-only pages the detector can miss).
/// Derived from the real extraction, so the result is independent of whether
/// OCR is enabled.
pub fn merge_ocr_pages(detected: &[u32], page_markdowns: &[String]) -> Vec<u32> {
  let mut pages: Vec<u32> = detected.to_vec();
  for (i, md) in page_markdowns.iter().enumerate() {
    if md.trim().is_empty() {
      pages.push((i + 1) as u32);
    }
  }
  pages.sort_unstable();
  pages.dedup();
  pages
}

/// Parse a page-range spec (`"1-5,8,12-14"`) into a sorted, deduped list of
/// 1-indexed page numbers, clamped to `page_count`. Returns `None` for an
/// empty/blank spec (meaning "the whole document"). Malformed tokens are
/// skipped; if no token yields a valid page the function falls back to `None`.
pub fn parse_page_range(spec: Option<&str>, page_count: u32) -> Option<Vec<u32>> {
  let spec = spec?.trim();
  if spec.is_empty() {
    return None;
  }
  let mut pages: Vec<u32> = Vec::new();
  for token in spec.split(',') {
    let token = token.trim();
    if token.is_empty() {
      continue;
    }
    if let Some((a, b)) = token.split_once('-') {
      let Ok(a) = a.trim().parse::<u32>() else {
        continue;
      };
      let Ok(b) = b.trim().parse::<u32>() else {
        continue;
      };
      let (lo, hi) = (a.min(b), a.max(b));
      for p in lo..=hi {
        if p >= 1 && p <= page_count {
          pages.push(p);
        }
      }
    } else if let Ok(p) = token.parse::<u32>() {
      if p >= 1 && p <= page_count {
        pages.push(p);
      }
    }
  }
  pages.sort_unstable();
  pages.dedup();
  if pages.is_empty() { None } else { Some(pages) }
}

/// Group positioned items into visual lines (top-to-bottom, then left-to-right).
#[cfg(test)]
fn group_lines<'a>(items: &[&'a TextItem]) -> Vec<Vec<&'a TextItem>> {
  group_lines_with_meta(items).0
}

/// Like [`group_lines`] but also returns the geometry of every **non-empty**
/// visual line, aligned 1:1 with the returned lines (empty lines carry no
/// output, so they are skipped in both vectors).
fn group_lines_with_meta<'a>(items: &[&'a TextItem]) -> (Vec<Vec<&'a TextItem>>, Vec<LineMeta>) {
  let mut sorted: Vec<&TextItem> = items.to_vec();
  sorted.sort_by(|a, b| b.y.total_cmp(&a.y).then_with(|| a.x.total_cmp(&b.x)));

  let mut lines: Vec<Vec<&TextItem>> = Vec::new();
  let mut metas: Vec<LineMeta> = Vec::new();
  let mut line_y: Option<f32> = None;
  let mut line_font: f32 = 12.0;
  for item in sorted {
    if let Some(y) = line_y {
      let tolerance = (line_font * 0.5).max(3.0);
      if (item.y - y).abs() <= tolerance {
        lines.last_mut().expect("line exists").push(item);
        continue;
      }
    }
    lines.push(vec![item]);
    line_y = Some(item.y);
    line_font = item.font_size.max(1.0);
  }
  for line in &mut lines {
    line.sort_by(|a, b| a.x.total_cmp(&b.x));
  }
  for line in &lines {
    let x0 = line.iter().map(|it| it.x).fold(f32::INFINITY, f32::min);
    let x1 = line.iter().map(|it| it.x + it.width).fold(0.0f32, f32::max);
    let font_size = line
      .iter()
      .map(|it| it.font_size)
      .fold(0.0f32, f32::max)
      .max(1.0);
    let y = line.iter().map(|it| it.y).fold(f32::NEG_INFINITY, f32::max);
    metas.push(LineMeta {
      y,
      font_size,
      x0: if x0.is_finite() { x0 } else { 0.0 },
      x1: x1.max(x0),
    });
  }
  (lines, metas)
}

/// Group positioned items into rows of cells. Each visual line becomes a row;
/// within a line, items (and the multi-space column gaps inside a merged item)
/// are split into individual cells. Empty cells are dropped, and lines that
/// end up empty are skipped.
///
/// This is the shared backbone of [`lines_to_markdown`] (plain-text join) and
/// [`lines_to_table_markdown`] (GFM table), so both produce the same row/cell
/// structure from the same input.
fn group_cells(items: &[&TextItem]) -> Vec<Vec<String>> {
  group_cells_with_meta(items).0
}

/// Like [`group_cells`] but also returns the geometry of every non-empty row,
/// aligned 1:1 with the returned rows (only rows that survive into the output
/// get a [`LineMeta`], so `markdown.lines().count() == meta.len()` holds).
fn group_cells_with_meta(items: &[&TextItem]) -> (Vec<Vec<String>>, Vec<LineMeta>) {
  let (lines, line_metas) = group_lines_with_meta(items);
  let mut rows = Vec::with_capacity(lines.len());
  let mut metas = Vec::with_capacity(lines.len());
  for (line, meta) in lines.into_iter().zip(line_metas) {
    let mut cells: Vec<String> = Vec::new();
    for it in line {
      let trimmed = it.text.trim();
      match split_at_column_gaps(trimmed) {
        Some(parts) => cells.extend(parts),
        None => cells.push(trimmed.to_string()),
      }
    }
    cells.retain(|p| !p.is_empty());
    if !cells.is_empty() {
      rows.push(cells);
      metas.push(meta);
    }
  }
  (rows, metas)
}

/// Render every visual line as its own markdown line, joining the line's cells
/// with `separator` (see [`rebuild_pages`]); an empty separator collapses
/// to a single space.
///
/// PDF producers often write each row of a borderless grid as one text run, so
/// pdf-inspector returns a single item whose cells are separated by runs of
/// extra spaces. Those runs are split into cells here (`split_at_column_gaps`),
/// so the separator appears between the columns of every row - not just rows
/// whose cells happen to be separate items.
#[cfg(test)]
fn lines_to_markdown(items: &[&TextItem], separator: &str) -> String {
  lines_to_markdown_with_meta(items, separator).0
}

/// Like [`lines_to_markdown`] but also returns the per-line geometry of every
/// output line, aligned 1:1 with `markdown.lines()` (empty rows are skipped in
/// both). Used to carry geometry into the paragraph-join policy.
fn lines_to_markdown_with_meta(items: &[&TextItem], separator: &str) -> (String, Vec<LineMeta>) {
  let join = if separator.trim().is_empty() {
    " "
  } else {
    separator
  };
  let (rows, metas) = group_cells_with_meta(items);
  let markdown = rows
    .iter()
    .map(|cells| cells.join(join))
    .collect::<Vec<_>>()
    .join("\n");
  (markdown, metas)
}

/// Rebuild a page as a GFM table from its positioned items, used when an
/// exclusion region touches a table page (see [`rebuild_pages_filtered`]).
///
/// The original GFM table produced by pdf-inspector cannot be filtered by
/// region, so instead the surviving items (exclusions already applied by
/// [`rebuild_pages_filtered`] via [`region_exclude::hits_item`] /
/// [`region_exclude::split_outside`]) are regrouped into rows and cells by
/// [`group_cells`] and emitted as a fresh GFM table: the first row is the
/// header, followed by the `---` delimiter, then the data rows. Shorter rows
/// are padded with empty cells so every row has the same column count.
///
/// This keeps the page recognised as a table (the bug where an all-table PDF
/// collapsed to `text_separator`-joined plain text on the excluded page) while
/// still honouring the exclusion - the dropped items simply vanish from the
/// rebuilt table.
fn lines_to_table_markdown(items: &[&TextItem]) -> String {
  let rows = group_cells(items);
  if rows.is_empty() {
    return String::new();
  }
  let ncols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
  if ncols == 0 {
    return String::new();
  }
  let padded: Vec<Vec<String>> = rows
    .iter()
    .map(|r| {
      let mut row = r.clone();
      while row.len() < ncols {
        row.push(String::new());
      }
      row
    })
    .collect();

  let mut out = String::new();
  out.push('|');
  for cell in &padded[0] {
    out.push(' ');
    out.push_str(cell);
    out.push_str(" |");
  }
  out.push('\n');
  out.push('|');
  for _ in 0..ncols {
    out.push_str(" --- |");
  }
  out.push('\n');
  for row in &padded[1..] {
    out.push('|');
    for cell in row {
      out.push(' ');
      out.push_str(cell);
      out.push_str(" |");
    }
    out.push('\n');
  }
  // Match lines_to_markdown: no trailing newline.
  if out.ends_with('\n') {
    out.pop();
  }
  out
}

/// Rebuild a table-flagged page without pdf-inspector's markdown pass.
///
/// The page is first grouped into visual rows/cells ([`group_cells_with_meta`]).
/// Contiguous runs of at least two multi-cell rows become one GFM table block
/// (first row as header, `---` delimiter, remaining rows padded to the widest
/// row); single-cell rows keep their original order as ordinary markdown lines
/// (title, intro paragraph, footnote, ...). This is the large-document fallback
/// for table pages: pdf-inspector 1.25's `extract_pages_markdown_mem(Some(pages))`
/// re-decodes the whole file and scans every item for every selected page
/// (O(selected × items)), which is unusable on large table-heavy PDFs.
///
/// Watermark items have already been dropped from `items`, and the caller
/// still applies text-level [`watermark::strip_markdown`] afterwards for the
/// same watermark strings embedded in table cells.
pub fn lines_to_mixed_table_markdown(items: &[&TextItem], separator: &str) -> String {
  let (rows, _) = group_cells_with_meta(items);
  let join = if separator.trim().is_empty() {
    " "
  } else {
    separator
  };
  let format_row = |row: &[String], ncols: usize| -> String {
    let mut line = String::from("|");
    for col in 0..ncols {
      line.push(' ');
      if let Some(cell) = row.get(col) {
        line.push_str(cell.trim());
      }
      line.push_str(" |");
    }
    line
  };

  let mut lines: Vec<String> = Vec::new();
  let mut i = 0usize;
  while i < rows.len() {
    if rows[i].len() < 2 {
      lines.push(rows[i].join(join));
      i += 1;
      continue;
    }
    let start = i;
    while i < rows.len() && rows[i].len() >= 2 {
      i += 1;
    }
    if i - start < 2 {
      // A lone multi-cell line is not a table grid; keep it as plain text.
      lines.push(rows[start].join(join));
      continue;
    }
    let block = &rows[start..i];
    let ncols = block.iter().map(Vec::len).max().unwrap_or(0);
    let mut table = String::new();
    table.push_str(&format_row(&block[0], ncols));
    table.push('\n');
    table.push('|');
    for _ in 0..ncols {
      table.push_str(" --- |");
    }
    for row in &block[1..] {
      table.push('\n');
      table.push_str(&format_row(row, ncols));
    }
    lines.push(table);
  }
  lines.join("\n")
}

/// Split `text` at runs of 2+ consecutive whitespace characters (the visible
/// column gaps left by single-run rows). `char::is_whitespace` covers ASCII
/// space, the full-width U+3000 and the non-breaking U+00A0, so CJK rows
/// separated by full-width spaces (`姓名    年龄`) split correctly. Pieces are
/// trimmed and empty ones dropped; returns `None` when there is no such run, so
/// a single intact cell keeps its exact text (single spaces inside a cell /
/// normal prose stay untouched).
fn split_at_column_gaps(text: &str) -> Option<Vec<String>> {
  let chars: Vec<char> = text.chars().collect();
  let mut cells: Vec<String> = Vec::new();
  let mut seg_start = 0usize;
  let mut i = 0usize;
  while i < chars.len() {
    if chars[i].is_whitespace() && i + 1 < chars.len() && chars[i + 1].is_whitespace() {
      let cell: String = chars[seg_start..i].iter().collect();
      if !cell.trim().is_empty() {
        cells.push(cell.trim().to_string());
      }
      while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
      }
      seg_start = i;
    } else {
      i += 1;
    }
  }
  let last: String = chars[seg_start..].iter().collect();
  if !last.trim().is_empty() {
    cells.push(last.trim().to_string());
  }
  if cells.len() >= 2 { Some(cells) } else { None }
}

#[cfg(test)]
mod tests {
  use super::*;
  use pdf_inspector::extractor::ItemType;

  fn item(text: &str, x: f32, y: f32, width: f32, font_size: f32) -> TextItem {
    TextItem {
      text: text.to_string(),
      x,
      y,
      width,
      height: font_size,
      font: "F".to_string(),
      font_tag: "F2".to_string(),
      legacy_symbol_rewrite: false,
      font_size,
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

  fn grid_items() -> Vec<TextItem> {
    vec![
      item("姓名", 72.0, 800.0, 24.0, 12.0),
      item("年龄", 240.0, 800.0, 24.0, 12.0),
      item("城市", 360.0, 800.0, 24.0, 12.0),
      item("张三", 72.0, 780.0, 24.0, 12.0),
      item("28", 240.0, 780.0, 16.0, 12.0),
      item("北京", 360.0, 780.0, 24.0, 12.0),
      item("李四", 72.0, 760.0, 24.0, 12.0),
      item("35", 240.0, 760.0, 16.0, 12.0),
      item("上海", 360.0, 760.0, 24.0, 12.0),
    ]
  }

  #[test]
  fn groups_into_visual_lines() {
    let items = grid_items();
    let refs: Vec<&TextItem> = items.iter().collect();
    let lines = group_lines(&refs);
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0][0].text, "姓名");
  }

  #[test]
  fn line_breaks_preserve_each_row() {
    let items = grid_items();
    let refs: Vec<&TextItem> = items.iter().collect();
    let md = lines_to_markdown(&refs, " ");
    assert_eq!(md, "姓名 年龄 城市\n张三 28 北京\n李四 35 上海");
  }

  /// The configured text separator (default `|`, the app's "连接符") joins the
  /// items of a visual line, mirroring what the OCR engine does for OCR boxes.
  #[test]
  fn text_separator_joins_same_line_items() {
    let items = grid_items();
    let refs: Vec<&TextItem> = items.iter().collect();
    assert_eq!(
      lines_to_markdown(&refs, "|"),
      "姓名|年龄|城市\n张三|28|北京\n李四|35|上海"
    );
    // A blank separator falls back to a space so words never glue together.
    assert_eq!(
      lines_to_markdown(&refs, ""),
      "姓名 年龄 城市\n张三 28 北京\n李四 35 上海"
    );
  }

  /// Rows that pdf-inspector merged into a single item (written as one text
  /// run with visible multi-space column gaps) must still get the separator on
  /// every row's columns, exactly like the per-cell header row.
  #[test]
  fn merged_rows_split_at_column_gaps_and_get_the_separator() {
    let items = vec![
      item("Name", 72.0, 790.0, 32.0, 12.0),
      item("Age", 190.0, 790.0, 21.0, 12.0),
      item("City", 310.0, 790.0, 21.0, 12.0),
      item("Alice    28    Beijing", 72.0, 770.0, 102.0, 12.0),
      item("Bob    35    Shanghai", 72.0, 750.0, 112.0, 12.0),
    ];
    let refs: Vec<&TextItem> = items.iter().collect();
    assert_eq!(
      lines_to_markdown(&refs, "|"),
      "Name|Age|City\nAlice|28|Beijing\nBob|35|Shanghai"
    );
  }

  /// A single space between words is normal spacing, not a column gap: prose
  /// and CW/CJK lines must not be fragmented by the splitter.
  #[test]
  fn single_space_runs_are_left_alone() {
    let items = vec![item("This is prose", 72.0, 790.0, 80.0, 12.0)];
    let refs: Vec<&TextItem> = items.iter().collect();
    assert_eq!(lines_to_markdown(&refs, "|"), "This is prose");
    // No leading/trailing garbage either.
    let items2 = vec![item("  padded   ", 72.0, 790.0, 60.0, 12.0)];
    let refs2: Vec<&TextItem> = items2.iter().collect();
    assert_eq!(lines_to_markdown(&refs2, "|"), "padded");
  }

  /// CJK / latin rows separated by full-width (U+3000) or non-breaking runs
  /// split into columns too, not just ASCII double-space runs.
  #[test]
  fn full_width_and_nbsp_runs_split_cjk_columns() {
    assert_eq!(
      split_at_column_gaps("姓名　　年龄　　部门"),
      Some(vec![
        "姓名".to_string(),
        "年龄".to_string(),
        "部门".to_string()
      ])
    );
    assert_eq!(
      split_at_column_gaps("P1\u{a0}\u{a0}P2"),
      Some(vec!["P1".to_string(), "P2".to_string()])
    );
    // A single space (half or full width) inside a cell / prose is untouched.
    assert_eq!(split_at_column_gaps("hello world"), None);
    assert_eq!(split_at_column_gaps("你好 世界"), None);
  }

  #[test]
  fn parse_page_range_handles_specs() {
    // Blank spec => whole document (None).
    assert_eq!(parse_page_range(None, 20), None);
    assert_eq!(parse_page_range(Some("   "), 20), None);
    // Basic ranges, single pages, mixing, clamping and dedup.
    assert_eq!(parse_page_range(Some("1-5"), 20), Some(vec![1, 2, 3, 4, 5]));
    assert_eq!(
      parse_page_range(Some("1-5,8,12-14"), 20),
      Some(vec![1, 2, 3, 4, 5, 8, 12, 13, 14])
    );
    // Reversed range and clamping to page_count (20 is the max).
    assert_eq!(
      parse_page_range(Some("5-2,30,20"), 20),
      Some(vec![2, 3, 4, 5, 20])
    );
    // Numbers out of range and 0 are dropped.
    assert_eq!(parse_page_range(Some("0,99,3"), 10), Some(vec![3]));
    // Malformed tokens are skipped; when nothing parses, None.
    assert_eq!(parse_page_range(Some("x,y"), 10), None);
  }

  #[test]
  fn excluding_a_column_keeps_the_other_columns() {
    // A 3x3 grid where the last column (城市/北京/上海) is excluded via a
    // full-height band on the right side of the page.
    let items = grid_items();
    let spec = ExcludeRegions {
      pages: vec![crate::models::PageExclude {
        page: 1,
        rects: vec![crate::models::RegionRect {
          x: 340.0,
          y: 0.0,
          width: 260.0,
          height: 900.0,
        }],
        page_x: 0.0,
        page_y: 0.0,
        page_width: 595.0,
        page_height: 842.0,
      }],
      use_for_all_pages: None,
      total_pages: Some(1),
    };
    let ranges = page_ranges(&items, 1);
    let pages = ["original".to_string()];
    let metas = [Vec::new()];
    let scan = WatermarkScan::default();
    let out = rebuild_pages_filtered(
      &pages,
      &metas,
      &items,
      &ranges,
      &[],
      &[],
      &[false],
      Some(&spec),
      &scan,
      " ",
      None,
    );
    let expected = "姓名 年龄\n张三 28\n李四 35";
    assert_eq!(out[0].markdown, expected);
  }

  // --- group_cells / lines_to_table_markdown ---

  #[test]
  fn group_cells_splits_rows_and_columns() {
    let items = grid_items();
    let refs: Vec<&TextItem> = items.iter().collect();
    let rows = group_cells(&refs);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0], vec!["姓名", "年龄", "城市"]);
    assert_eq!(rows[1], vec!["张三", "28", "北京"]);
    assert_eq!(rows[2], vec!["李四", "35", "上海"]);
  }

  /// Merged single-item rows (one text run with multi-space column gaps) are
  /// split into cells the same way plain rows are, so the GFM table stays
  /// rectangular.
  #[test]
  fn group_cells_splits_merged_rows() {
    let items = vec![
      item("Name", 72.0, 790.0, 32.0, 12.0),
      item("Age", 190.0, 790.0, 21.0, 12.0),
      item("City", 310.0, 790.0, 21.0, 12.0),
      item("Alice    28    Beijing", 72.0, 770.0, 102.0, 12.0),
      item("Bob    35    Shanghai", 72.0, 750.0, 112.0, 12.0),
    ];
    let refs: Vec<&TextItem> = items.iter().collect();
    let rows = group_cells(&refs);
    assert_eq!(rows[0], vec!["Name", "Age", "City"]);
    assert_eq!(rows[1], vec!["Alice", "28", "Beijing"]);
    assert_eq!(rows[2], vec!["Bob", "35", "Shanghai"]);
  }

  #[test]
  fn lines_to_table_markdown_emits_valid_gfm() {
    let items = grid_items();
    let refs: Vec<&TextItem> = items.iter().collect();
    let md = lines_to_table_markdown(&refs);
    let expected = "\
| 姓名 | 年龄 | 城市 |
| --- | --- | --- |
| 张三 | 28 | 北京 |
| 李四 | 35 | 上海 |";
    assert_eq!(md, expected);
  }

  /// Shorter rows are padded with empty cells so the table stays rectangular
  /// even after an exclusion removes a cell from some rows.
  #[test]
  fn lines_to_table_markdown_pads_uneven_rows() {
    let items = vec![
      item("A", 72.0, 790.0, 10.0, 12.0),
      item("B", 150.0, 790.0, 10.0, 12.0),
      item("C", 72.0, 770.0, 10.0, 12.0),
      // Second row has only one cell - padded to two columns.
    ];
    let refs: Vec<&TextItem> = items.iter().collect();
    let md = lines_to_table_markdown(&refs);
    // Plain concatenation keeps the expectation independent of the checkout's
    // line-ending style (CRLF would leave indentation after `\` already).
    let expected = ["| A | B |", "| --- | --- |", "| C |  |"].join("\n");
    assert_eq!(md, expected);
  }

  #[test]
  fn lines_to_table_markdown_empty_items_yields_empty_string() {
    let refs: Vec<&TextItem> = Vec::new();
    assert_eq!(lines_to_table_markdown(&refs), "");
  }

  // --- rebuild_pages_filtered: exclusions keep table pages as tables ---

  /// Regression for the reported bug: a text-type PDF that is entirely tables,
  /// when an exclusion region is drawn on the first page, must keep that page
  /// as a GFM table - not collapse to `text_separator`-joined plain text.
  #[test]
  fn excluded_table_page_is_rebuilt_as_gfm_table_not_plain_text() {
    let items = grid_items();
    let original_md =
      "| 姓名 | 年龄 | 城市 |\n| --- | --- | --- |\n| 张三 | 28 | 北京 |\n| 李四 | 35 | 上海 |";
    let spec = ExcludeRegions {
      pages: vec![crate::models::PageExclude {
        page: 1,
        // Exclude the 城市/北京/上海 column (right band).
        rects: vec![crate::models::RegionRect {
          x: 340.0,
          y: 0.0,
          width: 260.0,
          height: 900.0,
        }],
        page_x: 0.0,
        page_y: 0.0,
        page_width: 595.0,
        page_height: 842.0,
      }],
      use_for_all_pages: None,
      total_pages: Some(1),
    };
    let ranges = page_ranges(&items, 1);
    let pages = [original_md.to_string()];
    let metas = [Vec::new()];
    let scan = WatermarkScan::default();
    let out = rebuild_pages_filtered(
      &pages,
      &metas,
      &items,
      &ranges,
      &[1], // page 1 is a table page
      &[],
      &[false], // text page, no OCR
      Some(&spec),
      &scan,
      "|",
      None,
    );
    assert_eq!(out.len(), 1);
    // The page is still a GFM table (has the delimiter row), and the excluded
    // 城市 column is gone.
    let expected = "\
| 姓名 | 年龄 |
| --- | --- |
| 张三 | 28 |
| 李四 | 35 |";
    assert_eq!(out[0].markdown, expected);
  }

  /// A non-table excluded page still degrades to plain-text lines (the existing
  /// behaviour is unchanged - only table pages get the GFM rebuild).
  #[test]
  fn excluded_non_table_page_still_uses_plain_text_lines() {
    let items = vec![
      item("hello", 72.0, 790.0, 40.0, 12.0),
      item("world", 72.0, 770.0, 40.0, 12.0),
    ];
    let spec = ExcludeRegions {
      pages: vec![crate::models::PageExclude {
        page: 1,
        // Band covers only "hello" (y≈790-802); "world" (y≈770-782) is below it.
        rects: vec![crate::models::RegionRect {
          x: 0.0,
          y: 800.0,
          width: 595.0,
          height: 20.0,
        }],
        page_x: 0.0,
        page_y: 0.0,
        page_width: 595.0,
        page_height: 842.0,
      }],
      use_for_all_pages: None,
      total_pages: Some(1),
    };
    let ranges = page_ranges(&items, 1);
    let pages = ["hello\nworld".to_string()];
    let metas = [Vec::new()];
    let scan = WatermarkScan::default();
    let out = rebuild_pages_filtered(
      &pages,
      &metas,
      &items,
      &ranges,
      &[], // no table pages
      &[],
      &[false],
      Some(&spec),
      &scan,
      "|",
      None,
    );
    // "hello" was excluded; "world" survives as a plain line, not a table.
    assert_eq!(out[0].markdown, "world");
  }

  /// A table page that is NOT excluded keeps its original markdown verbatim
  /// (the exclusion must not touch untouched table pages).
  #[test]
  fn non_excluded_table_page_keeps_original_markdown() {
    let items = grid_items();
    let original_md = "| 姓名 | 年龄 | 城市 |\n| --- | --- | --- |\n| 张三 | 28 | 北京 |";
    let spec = ExcludeRegions {
      pages: vec![crate::models::PageExclude {
        page: 2, // exclusion is on page 2, not page 1
        rects: vec![crate::models::RegionRect {
          x: 0.0,
          y: 0.0,
          width: 100.0,
          height: 100.0,
        }],
        page_x: 0.0,
        page_y: 0.0,
        page_width: 595.0,
        page_height: 842.0,
      }],
      use_for_all_pages: None,
      total_pages: Some(2),
    };
    let ranges = page_ranges(&items, 2);
    let pages = [original_md.to_string(), "page two".to_string()];
    let metas = [Vec::new(), Vec::new()];
    let scan = WatermarkScan::default();
    let out = rebuild_pages_filtered(
      &pages,
      &metas,
      &items,
      &ranges,
      &[1],
      &[],
      &[false, false],
      Some(&spec),
      &scan,
      "|",
      None,
    );
    assert_eq!(out[0].markdown, original_md);
  }

  // --- rebuild_pages_filtered: watermark removal (00023) ---

  fn watermark_opts() -> watermark::WatermarkOptions {
    watermark::WatermarkOptions {
      enabled: true,
      keywords: Vec::new(),
    }
  }

  fn diagonal_watermark(text: &str, x: f32, y: f32) -> TextItem {
    let mut it = item(text, x, y, 80.0, 40.0);
    it.rotation = 45.0;
    it.fill_color = Some([210, 210, 210]);
    it
  }

  #[test]
  fn page_ranges_slice_each_page_from_a_page_sorted_slice() {
    let mut items = vec![
      item("p1a", 0.0, 0.0, 10.0, 12.0),
      item("p1b", 0.0, 20.0, 10.0, 12.0),
      item("p3", 0.0, 0.0, 10.0, 12.0),
    ];
    items[2].page = 3;
    // Pages absent from the items (2 and 4) keep the default empty range.
    assert_eq!(
      page_ranges(&items, 4),
      vec![(0, 2), (0, 0), (2, 3), (0, 0)]
    );
    // The index only covers the pages the caller asked about.
    assert_eq!(page_ranges(&items, 2), vec![(0, 2), (0, 0)]);
  }

  #[test]
  fn rebuild_pages_reads_only_the_items_of_its_own_page() {
    let mut items = vec![
      item("alpha", 72.0, 790.0, 40.0, 12.0),
      item("beta", 72.0, 770.0, 40.0, 12.0),
    ];
    for it in &mut items {
      it.page = 2;
    }
    let pages = vec![
      pdf_inspector::PageMarkdown {
        page: 0,
        markdown: "page one".to_string(),
        needs_ocr: false,
        ocr_reason: None,
      },
      pdf_inspector::PageMarkdown {
        page: 1,
        markdown: "page two".to_string(),
        needs_ocr: false,
        ocr_reason: None,
      },
    ];
    let ranges = page_ranges(&items, 2);
    let out = rebuild_pages(&pages, &items, &ranges, &[], " ");
    // Page 1 has no items, so its original markdown is kept as-is; page 2 is
    // rebuilt from its own slice only.
    assert_eq!(out[0].markdown, "page one");
    assert_eq!(out[1].markdown, "alpha\nbeta");
  }

  #[test]
  fn watermark_item_is_dropped_from_a_rebuilt_text_page() {
    let items = vec![
      item("hello", 72.0, 790.0, 40.0, 12.0),
      item("world", 72.0, 770.0, 40.0, 12.0),
      diagonal_watermark("CONFIDENTIAL", 100.0, 300.0),
    ];
    let scan = watermark::scan(&items, &watermark_opts());
    assert_eq!(scan.removed_items, 1);
    let ranges = page_ranges(&items, 1);
    let pages = ["hello\nworld\nCONFIDENTIAL".to_string()];
    let metas = [Vec::new()];
    let out = rebuild_pages_filtered(
      &pages,
      &metas,
      &items,
      &ranges,
      &[],
      &[],
      &[false],
      None,
      &scan,
      " ",
      None,
    );
    assert_eq!(out[0].markdown, "hello\nworld");
  }

  #[test]
  fn watermark_only_hit_on_a_table_page_strips_the_cell_and_keeps_the_table() {
    let mut items = grid_items();
    items.push(diagonal_watermark("DRAFT", 150.0, 300.0));
    let original_md = "\
| 姓名 | 年龄 | 城市 |
| --- | --- | --- |
| 张三 | 28 | DRAFT |
| 李四 | 35 | 上海 |";
    let scan = watermark::scan(&items, &watermark_opts());
    assert_eq!(scan.removed_items, 1);
    let ranges = page_ranges(&items, 1);
    let pages = [original_md.to_string()];
    let metas = [Vec::new()];
    let out = rebuild_pages_filtered(
      &pages,
      &metas,
      &items,
      &ranges,
      &[1],
      &[],
      &[false],
      None,
      &scan,
      "|",
      None,
    );
    let expected = "\
| 姓名 | 年龄 | 城市 |
| --- | --- | --- |
| 张三 | 28 |  |
| 李四 | 35 | 上海 |";
    assert_eq!(out[0].markdown, expected);
  }

  #[test]
  fn disabled_or_empty_scan_keeps_cached_markdown_byte_identical() {
    let items = grid_items();
    let original_md = "| 姓名 | 年龄 | 城市 |\n| --- | --- | --- |\n| 张三 | 28 | DRAFT |";
    let empty = WatermarkScan::default();
    let ranges = page_ranges(&items, 1);
    let pages = [original_md.to_string()];
    let metas = [Vec::new()];
    let out = rebuild_pages_filtered(
      &pages,
      &metas,
      &items,
      &ranges,
      &[1],
      &[],
      &[false],
      None,
      &empty,
      "|",
      None,
    );
    assert_eq!(out[0].markdown, original_md);
    let off = watermark::WatermarkOptions {
      enabled: false,
      keywords: vec!["draft".to_string()],
    };
    assert!(watermark::scan(&items, &off).is_empty());
  }
}
