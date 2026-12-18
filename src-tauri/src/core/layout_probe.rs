//! Cheap layout probes over positioned items (docs/design/00026 P1 / P2-10).
//!
//! The legacy extraction decoded the whole document twice: once for per-page
//! markdown, once for positioned items. The item pass alone is enough to
//! rebuild every plain-text page, so the markdown pass is only needed for pages
//! whose upstream result we must keep verbatim. These probes decide that, using
//! nothing but the items that are already in memory:
//!
//! * [`analyze`] - one sharded pass yielding, per page, whether the page is a
//!   table, a multi-column layout, or unreadable text.
//! * [`table_like_pages`] - pages where pdf-inspector's own table markdown must
//!   win.
//! * [`multi_column_pages`] - pages laid out in two or more text columns, where
//!   paragraph joining must not splice column ends together (00013 G0-b).
//! * [`garbled_pages`] - pages whose decoded text is unusable (GID fonts,
//!   private-use glyphs), which OCR routing must still flag.
//!
//! The probes are intentionally generous: a false positive only means that page
//! takes the slower upstream path, while a false negative could silently change
//! the output. `table_signal` is the one probe that must stay precise - a plain
//! two-column page is not a table.
//!
//! `items` must be sorted by page; `ranges` is the matching
//! [`crate::core::grid_rebuild::page_ranges`] index.

use pdf_inspector::extractor::ItemType;
use pdf_inspector::TextItem;

use crate::core::grid_rebuild::page_ranges;

/// Two items on the same visual line may differ by this much in `y` (points).
const ROW_TOLERANCE: f32 = 3.0;
/// Horizontal gap (points) that separates two cells / columns on one line.
const CELL_GAP: f32 = 12.0;
/// A page needs at least this many aligned multi-cell rows to count as a table.
const MIN_TABLE_ROWS: usize = 3;
/// Two-column pages: a row's segments must be at least this wide (fraction of
/// the page width) to read as text columns instead of table cells.
const COLUMN_MIN_WIDTH_RATIO: f32 = 0.25;

/// One visual line: its `y` and the x-spans of the cells on it.
type Row = (f32, Vec<(f32, f32)>);

fn page_text_items<'a>(
  items: &'a [TextItem],
  ranges: &[(u32, u32)],
  page: u32,
) -> &'a [TextItem] {
  ranges
    .get(page.saturating_sub(1) as usize)
    .map(|&(start, end)| items.get(start as usize..end as usize).unwrap_or(&[]))
    .unwrap_or(&[])
}

/// Group a page's text items into visual rows and the cell spans on each row.
fn rows_of(page_items: &[TextItem]) -> Vec<Row> {
  let mut rows: Vec<Row> = Vec::new();
  for item in page_items {
    if !matches!(item.item_type, ItemType::Text | ItemType::FormField) {
      continue;
    }
    if item.text.trim().is_empty() {
      continue;
    }
    match rows.iter_mut().find(|(y, _)| (item.y - *y).abs() <= ROW_TOLERANCE) {
      Some((_, spans)) => spans.push((item.x, item.x + item.width.max(0.0))),
      None => rows.push((item.y, vec![(item.x, item.x + item.width.max(0.0))])),
    }
  }
  for (_, spans) in rows.iter_mut() {
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    // Merge touching spans: a word split across items is one cell.
    let mut merged: Vec<(f32, f32)> = Vec::with_capacity(spans.len());
    for (start, end) in spans.iter().copied() {
      match merged.last_mut() {
        Some(last) if start - last.1 <= CELL_GAP => last.1 = last.1.max(end),
        _ => merged.push((start, end)),
      }
    }
    *spans = merged;
  }
  rows
}

/// Per-page layout signals, computed in one pass over the page's items.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageSignal {
  /// Rows line up into table cells: the upstream markdown must be kept.
  pub table: bool,
  /// Two or more text columns: paragraph joining must not splice them.
  pub columns: bool,
  /// Decoded text is unusable (GID font, private-use glyphs).
  pub garbled: bool,
}

fn table_signal(page_items: &[TextItem], rows: &[Row]) -> bool {
  let wide_rows = rows.iter().filter(|(_, spans)| spans.len() >= 3).count();
  if wide_rows >= MIN_TABLE_ROWS {
    return true;
  }
  // Two-cell rows are ambiguous: wide cells mean text columns, narrow cells
  // mean a two-column table.
  let two_cell: Vec<&(f32, f32)> = rows
    .iter()
    .filter(|(_, spans)| spans.len() == 2)
    .flat_map(|(_, spans)| spans.iter())
    .collect();
  if two_cell.len() < MIN_TABLE_ROWS * 2 {
    return false;
  }
  let page_width = page_items
    .iter()
    .map(|it| it.x + it.width.max(0.0))
    .fold(0.0f32, f32::max);
  let avg_width = two_cell.iter().map(|(s, e)| e - s).sum::<f32>() / two_cell.len() as f32;
  page_width > 0.0 && avg_width < page_width * COLUMN_MIN_WIDTH_RATIO
}

fn column_signal(rows: &[Row]) -> bool {
  let multi_cell_rows = rows.iter().filter(|(_, spans)| spans.len() >= 2).count();
  // A handful of split cells is a table row or a two-part footer; sustained
  // vertical banding across a quarter of the page is a column layout.
  multi_cell_rows >= 6 && multi_cell_rows * 4 >= rows.len()
}

fn garbled_signal(page_items: &[TextItem]) -> bool {
  let text: String = page_items
    .iter()
    .filter(|it| matches!(it.item_type, ItemType::Text | ItemType::FormField))
    .map(|it| it.text.as_str())
    .collect();
  !text.is_empty() && is_garbled(&text)
}

/// All signals for every page, in page order.
///
/// One pass instead of three (table / column / garble used to walk the items
/// separately), and sharded across threads for large documents
/// (docs/design/00026 P2-10).
pub fn analyze(items: &[TextItem], ranges: &[(u32, u32)], page_count: u32) -> Vec<PageSignal> {
  crate::core::par::map_pages(page_count, |page| {
    let page_items = page_text_items(items, ranges, page);
    if page_items.is_empty() {
      return PageSignal::default();
    }
    let rows = rows_of(page_items);
    PageSignal {
      table: table_signal(page_items, &rows),
      columns: column_signal(&rows),
      garbled: garbled_signal(page_items),
    }
  })
}

/// Pages whose rows line up into three or more cells - a real table, where the
/// upstream GFM markdown must be preserved.
#[allow(dead_code)]
pub fn table_like_pages(items: &[TextItem], ranges: &[(u32, u32)], page_count: u32) -> Vec<u32> {
  let mut pages = Vec::new();
  for page in 1..=page_count {
    let page_items = page_text_items(items, ranges, page);
    if page_items.is_empty() {
      continue;
    }
    if table_signal(page_items, &rows_of(page_items)) {
      pages.push(page);
    }
  }
  pages
}

/// Pages whose text flows in two or more columns.
///
/// The signal is the same aligned multi-cell rows, but here a hit means "do not
/// join lines across this page" rather than "keep the table". Erring towards
/// yes only costs paragraph joining, which is the safe direction.
#[allow(dead_code)]
pub fn multi_column_pages(
  items: &[TextItem],
  ranges: &[(u32, u32)],
  page_count: u32,
) -> Vec<u32> {
  let mut pages = Vec::new();
  for page in 1..=page_count {
    let page_items = page_text_items(items, ranges, page);
    if page_items.is_empty() {
      continue;
    }
    if column_signal(&rows_of(page_items)) {
      pages.push(page);
    }
  }
  pages
}

/// Whether decoded text looks unusable (private-use glyphs, replacement chars,
/// control bytes), the signature of a GID-encoded font pdf-inspector cannot map.
pub fn is_garbled(text: &str) -> bool {
  let mut total = 0usize;
  let mut bad = 0usize;
  for ch in text.chars() {
    if ch.is_whitespace() {
      continue;
    }
    total += 1;
    let code = ch as u32;
    let private_use =
      (0xE000..=0xF8FF).contains(&code) || (0xF0000..=0x10FFFD).contains(&code);
    let control = code < 0x20 || (0x7F..=0x9F).contains(&code);
    if private_use || control || ch == '\u{FFFD}' {
      bad += 1;
    }
  }
  total > 0 && bad * 10 >= total * 3
}

/// Pages whose text items decode to garbage, so OCR should still be offered.
#[allow(dead_code)]
pub fn garbled_pages(items: &[TextItem], ranges: &[(u32, u32)], page_count: u32) -> Vec<u32> {
  let mut pages = Vec::new();
  for page in 1..=page_count {
    let page_items = page_text_items(items, ranges, page);
    if garbled_signal(page_items) {
      pages.push(page);
    }
  }
  pages
}

/// `![Image: ImN](image)` lines for a page that carries no text, matching what
/// pdf-inspector's markdown pass emits for the same page.
pub fn image_placeholder_markdown(page_items: &[TextItem]) -> String {
  let mut images: Vec<&TextItem> = page_items
    .iter()
    .filter(|it| matches!(it.item_type, ItemType::Image))
    .collect();
  images.sort_by(|a, b| b.y.total_cmp(&a.y).then(a.x.total_cmp(&b.x)));
  images
    .iter()
    .map(|it| {
      let name = it
        .text
        .strip_prefix("[Image: ")
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&it.text);
      format!("![Image: {name}](image)")
    })
    .collect::<Vec<_>>()
    .join("\n")
}

/// Convenience wrapper used by the extraction cache: the pages that must come
/// from the upstream markdown pass.
#[allow(dead_code)]
pub fn upstream_required_pages(
  items: &[TextItem],
  ranges: &[(u32, u32)],
  page_count: u32,
) -> Vec<u32> {
  analyze(items, ranges, page_count)
    .iter()
    .enumerate()
    .filter(|(_, signal)| signal.table || signal.garbled)
    .map(|(index, _)| index as u32 + 1)
    .collect()
}

/// Pages whose paragraph joining must respect column boundaries.
#[allow(dead_code)]
pub fn column_pages(items: &[TextItem], ranges: &[(u32, u32)], page_count: u32) -> Vec<u32> {
  analyze(items, ranges, page_count)
    .iter()
    .enumerate()
    .filter(|(_, signal)| signal.columns)
    .map(|(index, _)| index as u32 + 1)
    .collect()
}

/// Re-exported so callers can build an index without importing `grid_rebuild`
/// (used by the tests here and by external probes).
#[allow(dead_code)]
pub fn ranges_for(items: &[TextItem], page_count: u32) -> Vec<(u32, u32)> {
  page_ranges(items, page_count)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn item(text: &str, page: u32, x: f32, y: f32, width: f32) -> TextItem {
    TextItem {
      text: text.to_string(),
      x,
      y,
      width,
      height: 12.0,
      font: "F".to_string(),
      font_tag: "F1".to_string(),
      legacy_symbol_rewrite: false,
      font_size: 12.0,
      page,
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

  fn image(page: u32, name: &str, x: f32, y: f32) -> TextItem {
    let mut it = item(&format!("[Image: {name}]"), page, x, y, 100.0);
    it.item_type = ItemType::Image;
    it.font_size = 80.0;
    it
  }

  /// A three-column table: three rows of three narrow, aligned cells.
  fn table_page(page: u32) -> Vec<TextItem> {
    let mut items = Vec::new();
    for row in 0..3 {
      let y = 700.0 - row as f32 * 20.0;
      items.push(item("Name", page, 72.0, y, 40.0));
      items.push(item("Age", page, 200.0, y, 30.0));
      items.push(item("City", page, 320.0, y, 40.0));
    }
    items
  }

  /// Two columns of wrapped prose: every row has two wide segments.
  fn two_column_page(page: u32) -> Vec<TextItem> {
    let mut items = Vec::new();
    for line in 0..20 {
      let y = 700.0 - line as f32 * 14.0;
      items.push(item("left column words here", page, 72.0, y, 240.0));
      items.push(item("right column words here", page, 330.0, y, 240.0));
    }
    items
  }

  #[test]
  fn three_cell_rows_are_a_table() {
    let items = table_page(1);
    let ranges = ranges_for(&items, 1);
    assert_eq!(table_like_pages(&items, &ranges, 1), vec![1]);
    // A table page is not a "column" page - the table flag already keeps
    // paragraph joining off it.
    assert!(multi_column_pages(&items, &ranges, 1).is_empty());
  }

  #[test]
  fn two_column_prose_is_not_a_table() {
    let items = two_column_page(1);
    let ranges = ranges_for(&items, 1);
    assert!(table_like_pages(&items, &ranges, 1).is_empty());
    assert_eq!(multi_column_pages(&items, &ranges, 1), vec![1]);
  }

  #[test]
  fn single_column_prose_has_no_signals() {
    let mut items = Vec::new();
    for i in 0..20 {
      items.push(item("a line of prose", 1, 72.0, 700.0 - i as f32 * 14.0, 450.0));
    }
    let ranges = ranges_for(&items, 1);
    assert!(table_like_pages(&items, &ranges, 1).is_empty());
    assert!(multi_column_pages(&items, &ranges, 1).is_empty());
    assert!(garbled_pages(&items, &ranges, 1).is_empty());
  }

  #[test]
  fn narrow_two_cell_rows_are_a_table() {
    let mut items = Vec::new();
    for i in 0..5 {
      let y = 700.0 - i as f32 * 14.0;
      items.push(item("field", 1, 72.0, y, 60.0));
      items.push(item("value", 1, 200.0, y, 50.0));
    }
    let ranges = ranges_for(&items, 1);
    assert_eq!(table_like_pages(&items, &ranges, 1), vec![1]);
  }

  #[test]
  fn private_use_glyphs_mark_a_page_garbled() {
    let items = vec![
      item("\u{E001}\u{E002}\u{E003}\u{E004}", 1, 72.0, 700.0, 80.0),
      item(
        "and a long run of readable words right here",
        1,
        72.0,
        680.0,
        300.0,
      ),
    ];
    let ranges = ranges_for(&items, 1);
    // Four glyphs among ~45 readable characters: below the 30% threshold.
    assert!(garbled_pages(&items, &ranges, 1).is_empty());
    let items = vec![item(
      "\u{E001}\u{E002}\u{E003}\u{E004}\u{E005}",
      1,
      72.0,
      700.0,
      80.0,
    )];
    let ranges = ranges_for(&items, 1);
    assert_eq!(garbled_pages(&items, &ranges, 1), vec![1]);
  }

  #[test]
  fn image_placeholders_follow_the_upstream_format() {
    let items = vec![image(1, "Im1", 300.0, 100.0), image(1, "Im0", 100.0, 500.0)];
    let md = image_placeholder_markdown(&items);
    assert_eq!(md, "![Image: Im0](image)\n![Image: Im1](image)");
  }

  #[test]
  fn analyze_reports_every_signal_per_page_in_order() {
    let mut items = table_page(1);
    items.extend(two_column_page(2));
    items.push(item(
      "\u{E001}\u{E002}\u{E003}\u{E004}\u{E005}",
      3,
      72.0,
      700.0,
      80.0,
    ));
    let ranges = ranges_for(&items, 3);
    let signals = analyze(&items, &ranges, 3);
    assert_eq!(signals.len(), 3);
    assert!(signals[0].table && !signals[0].garbled);
    assert!(signals[1].columns && !signals[1].table);
    assert!(signals[2].garbled && !signals[2].table);
    assert_eq!(upstream_required_pages(&items, &ranges, 3), vec![1, 3]);
    assert_eq!(column_pages(&items, &ranges, 3), vec![2]);
  }

  #[test]
  fn upstream_required_pages_unions_tables_and_garbage() {
    let mut items = table_page(1);
    items.push(item("second page text", 1, 72.0, 600.0, 200.0));
    let mut bad = item(
      "\u{E001}\u{E002}\u{E003}\u{E004}\u{E005}\u{E006}\u{E007}\u{E008}",
      2,
      72.0,
      700.0,
      40.0,
    );
    bad.page = 2;
    items.push(bad);
    let ranges = ranges_for(&items, 2);
    assert_eq!(upstream_required_pages(&items, &ranges, 2), vec![1, 2]);
  }
}