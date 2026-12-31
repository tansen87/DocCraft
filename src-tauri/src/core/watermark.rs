//! PDF watermark detection and removal (docs/design/00023).
//!
//! pdf-inspector itself has no watermark detection: repeated headers/footers
//! are the only furniture it strips. Its positioned [`TextItem`]s, however,
//! carry every signal needed to tell a watermark from body text:
//!
//! * `rotation` - diagonal watermarks report fractional angles (45°, 30°...),
//!   and pages whose text is predominantly rotated have their frame turned so
//!   body text reads as `0`;
//! * `fill_color` - light-grey / near-white fill;
//! * `font_size` - oversized relative to the document's body font median;
//! * `font` - watermark font names;
//! * `x / y / width / height / page` - cross-page repetition and anchoring.
//!
//! The scan is document-wide (repetition and the body font median need the
//! whole document) and purely in-memory: the extraction cache always keeps the
//! unfiltered result, exactly like the exclusion-region filter (00010).
//!
//! Two removal granularities:
//!
//! * **item level** ([`filter_items`]) - text pages rebuilt from `TextItem`s
//!   and the draw-table pipeline drop the offending items before grouping;
//! * **text level** ([`strip_markdown`]) - table pages (whose markdown is
//!   produced by pdf-inspector as a whole GFM table) and OCR pages only have
//!   text, so detected watermark strings are stripped from matching lines /
//!   table cells.
//!
//! Rules are deliberately conservative: a missed watermark is a cosmetic
//! nuisance, a deleted body line is data loss. Anything ambiguous (a single
//! page, horizontal, normal colour, normal size) is left alone and can be
//! handled through `keywords` or the manual exclusion regions.

use std::collections::{HashMap, HashSet};

use pdf_inspector::TextItem;
use pdf_inspector::extractor::ItemType;

/// Rotation (degrees) away from an axis multiple (0/90/180/270) at which a run
/// counts as oblique. Diagonal watermarks are the main use case.
pub const AXIS_TOL_DEG: f32 = 5.0;

/// Fill-colour luminance (0..=255, Rec.601) at or above which text is "pale".
pub const PALE_LUM: f32 = 190.0;

/// Font size must be at least `body_font * OVERSIZE_RATIO` ...
pub const OVERSIZE_RATIO: f32 = 1.6;
/// ... and at least `body_font + OVERSIZE_MIN_EXTRA` points to be oversized.
pub const OVERSIZE_MIN_EXTRA: f32 = 6.0;

/// Normalised text shorter than this (or longer than the max) is never treated
/// as a repeated watermark - too short is noise, too long is prose.
pub const REPEAT_MIN_LEN: usize = 2;
pub const REPEAT_MAX_LEN: usize = 60;

/// A repeated candidate must appear on at least `max(2, ceil(pages * RATIO))`
/// of the text-bearing pages.
pub const REPEAT_PAGE_RATIO: f32 = 0.5;

/// Tolerance (PDF points, per axis) for two occurrences to count as anchored
/// at the same position, and the fraction of pages that must agree.
pub const ANCHOR_TOL_PT: f64 = 24.0;
pub const ANCHOR_RATIO: f64 = 0.6;

/// Watermark filtering options (from `AppSettings`).
#[derive(Debug, Clone, Default)]
pub struct WatermarkOptions {
  pub enabled: bool,
  /// User-supplied watermark keywords (substring match on the normalised text,
  /// case-insensitive). A hit is always treated as a watermark.
  pub keywords: Vec<String>,
}

/// Result of scanning the whole document's positioned text items.
#[derive(Debug, Clone, Default)]
pub struct WatermarkScan {
  /// Indices (into the slice passed to [`scan`]) judged to be watermarks.
  pub drop_indices: HashSet<usize>,
  /// Normalised text of the dropped items, for [`strip_markdown`].
  pub texts: Vec<String>,
  pub removed_items: usize,
  pub removed_chars: usize,
  /// 1-indexed pages carrying at least one dropped item.
  pub pages: Vec<u32>,
}

impl WatermarkScan {
  pub fn is_empty(&self) -> bool {
    self.drop_indices.is_empty() && self.texts.is_empty()
  }
}

/// Normalise text for comparison: drop every whitespace character (so
/// "内部 资料" == "内部资料" and "water mark" == "watermark") and lowercase.
pub fn normalize(text: &str) -> String {
  text
    .chars()
    .filter(|c| !c.is_whitespace())
    .flat_map(|c| c.to_lowercase())
    .collect()
}

/// Angular distance from the run's baseline to the nearest multiple of 90°.
pub fn axis_distance(rotation: f32) -> f32 {
  let r = rotation.rem_euclid(90.0);
  r.min(90.0 - r)
}

/// True when `rotation` is within 3° of 90°, 180° or 270° (vertical / upside
/// down stamp).
fn is_vertical_or_upside_down(rotation: f32) -> bool {
  let r = rotation.rem_euclid(360.0);
  [90.0, 180.0, 270.0].iter().any(|m| (r - m).abs() <= 3.0)
}

/// Rec.601 luminance (0..=255) of an 8-bit sRGB fill colour.
fn luminance(rgb: [u8; 3]) -> f32 {
  0.299 * rgb[0] as f32 + 0.587 * rgb[1] as f32 + 0.114 * rgb[2] as f32
}

fn is_pale(color: Option<[u8; 3]>) -> bool {
  color.is_some_and(|c| luminance(c) >= PALE_LUM)
}

/// Font names that traditionally carry text watermarks.
fn font_hint(font: &str) -> bool {
  let lower = font.to_ascii_lowercase();
  if lower.contains("watermark") {
    return true;
  }
  lower
    .split(|c: char| !c.is_ascii_alphanumeric())
    .any(|tok| tok == "wm")
}

fn is_invisible(it: &TextItem) -> bool {
  matches!(it.render_mode, Some(3) | Some(7))
}

fn is_candidate(it: &TextItem) -> bool {
  matches!(it.item_type, ItemType::Text) && !it.text.trim().is_empty() && !is_invisible(it)
}

/// Per-page accumulator used by the first statistics pass. Only a compact
/// hash of the normalised text and the number of distinct pages it appears on
/// are kept; the strings themselves are never retained unless the text turns
/// out to be repeated (docs/design/00023 §性能).
#[derive(Debug, Default, Clone, Copy)]
struct PageCount {
  last_page: u32,
  pages: u32,
}

struct DocStats {
  body_font: f32,
  /// Normalised-text key per item (0 = not a repeat-range candidate). Kept so
  /// the anchor pass and the classification pass never re-normalise the whole
  /// document (docs/design/00023 §性能).
  keys: Vec<u64>,
  /// Repeated candidates only: key -> whether the occurrences are anchored.
  /// A key present in the map is repeated by definition; the value is
  /// `anchored`. Empty when no candidate repeats across enough pages.
  verdicts: HashMap<u64, bool>,
}

/// Stable 64-bit FNV-1a hash of a normalised string (length folded in so two
/// strings of different byte length never share a key trivially). Used only as
/// an in-memory grouping key for one scan; collisions between distinct
/// 2..=60-char strings are negligible and would at worst shade one extra
/// candidate. Forced odd so `0` can mean "no key".
fn norm_key(norm: &str) -> u64 {
  let mut hash = 0xcbf29ce484222325u64;
  for byte in norm.as_bytes() {
    hash ^= *byte as u64;
    hash = hash.wrapping_mul(0x100000001b3);
  }
  hash ^= (norm.len() as u64).wrapping_mul(0x9e3779b97f4a7c15);
  hash = hash.wrapping_mul(0x100000001b3);
  hash | 1
}

impl DocStats {
  /// Build the document-wide statistics in two linear passes over the items:
  ///
  /// 1. count distinct pages per candidate text (compact hash -> page count),
  ///    collect the char-weighted body-font histogram and record each item's
  ///    normalised-text key;
  /// 2. for the handful of texts that actually repeat across enough pages,
  ///    collect one bbox centre per page and decide `anchored` once.
  ///
  /// `order` yields `(original_index, item)` in stable page order, so
  /// `last_page` is enough to count distinct pages. It is an iterator (not a
  /// slice of references) so the common already-sorted case allocates no
  /// ordering vector at all.
  fn build<'a, I>(order: I, items_len: usize) -> Self
  where
    I: Iterator<Item = (usize, &'a TextItem)> + Clone,
  {
    let mut pages_with_text: HashSet<u32> = HashSet::new();
    // font_size bits -> total char weight (positive floats: bit order == value order).
    let mut fonts: HashMap<u32, usize> = HashMap::new();
    let mut counts: HashMap<u64, PageCount> = HashMap::new();
    let mut keys: Vec<u64> = vec![0; items_len];

    for (idx, it) in order.clone() {
      if !is_candidate(it) {
        continue;
      }
      pages_with_text.insert(it.page);
      let chars = it.text.chars().count();
      if axis_distance(it.rotation) <= AXIS_TOL_DEG && it.font_size > 0.0 {
        *fonts.entry(it.font_size.to_bits()).or_insert(0) += chars.max(1);
      }
      let norm = normalize(&it.text);
      let len = norm.chars().count();
      if (REPEAT_MIN_LEN..=REPEAT_MAX_LEN).contains(&len) {
        let key = norm_key(&norm);
        if let Some(slot) = keys.get_mut(idx) {
          *slot = key;
        }
        let entry = counts.entry(key).or_insert(PageCount {
          last_page: it.page,
          pages: 0,
        });
        if entry.pages == 0 || entry.last_page != it.page {
          entry.last_page = it.page;
          entry.pages += 1;
        }
      }
    }

    // Char-weighted median font size: robust against a few oversized items.
    let mut fonts: Vec<(u32, usize)> = fonts.into_iter().collect();
    fonts.sort_unstable_by_key(|(bits, _)| *bits);
    let total: usize = fonts.iter().map(|(_, weight)| *weight).sum();
    let mut body_font = 0.0f32;
    if total > 0 {
      let half = total as f64 / 2.0;
      let mut acc = 0usize;
      for (bits, weight) in &fonts {
        acc += *weight;
        if acc as f64 >= half {
          body_font = f32::from_bits(*bits);
          break;
        }
      }
    }

    let pages_with_text = pages_with_text.len() as u32;
    let threshold = ((pages_with_text as f32) * REPEAT_PAGE_RATIO).ceil() as usize;

    // Repeated texts are rare (watermarks, running headers, form labels);
    // everything else in `counts` is dropped here without ever allocating a
    // string for it.
    let mut verdicts: HashMap<u64, bool> = HashMap::new();
    if pages_with_text >= 2 {
      let threshold = threshold.max(2);
      verdicts.reserve(counts.len().min(64));
      for (&key, count) in &counts {
        if count.pages as usize >= threshold {
          verdicts.insert(key, false);
        }
      }
    }
    drop(counts);
    drop(fonts);

    // Second pass: anchor check for repeated candidates only. Occurrences are
    // visited in page order, so `last_page` keeps the first centre per page -
    // the same sample the old per-item median used.
    if !verdicts.is_empty() {
      struct Centers {
        last_page: u32,
        xs: Vec<f64>,
        ys: Vec<f64>,
      }
      let mut centers: HashMap<u64, Centers> = HashMap::with_capacity(verdicts.len());
      for (idx, it) in order {
        let Some(&key) = keys.get(idx) else { continue };
        if key == 0 || !verdicts.contains_key(&key) {
          continue;
        }
        if !is_candidate(it) {
          continue;
        }
        let entry = centers.entry(key).or_insert(Centers {
          last_page: 0,
          xs: Vec::new(),
          ys: Vec::new(),
        });
        if entry.xs.is_empty() || entry.last_page != it.page {
          entry.last_page = it.page;
          entry.xs.push(it.x as f64 + it.width as f64 / 2.0);
          entry.ys.push(it.y as f64 + it.height as f64 / 2.0);
        }
      }
      for (key, mut acc) in centers {
        let anchored = acc.xs.len() >= 2 && {
          let n = acc.xs.len();
          let (_, mx_ref, _) = acc.xs.select_nth_unstable_by(n / 2, |a, b| a.total_cmp(b));
          let mx = *mx_ref;
          let (_, my_ref, _) = acc.ys.select_nth_unstable_by(n / 2, |a, b| a.total_cmp(b));
          let my = *my_ref;
          let close = acc
            .xs
            .iter()
            .zip(acc.ys.iter())
            .filter(|(x, y)| (**x - mx).abs() <= ANCHOR_TOL_PT && (**y - my).abs() <= ANCHOR_TOL_PT)
            .count();
          close as f64 / n as f64 >= ANCHOR_RATIO
        };
        if let Some(slot) = verdicts.get_mut(&key) {
          *slot = anchored;
        }
      }
    }

    Self {
      body_font,
      keys,
      verdicts,
    }
  }

  fn is_oversized(&self, font_size: f32) -> bool {
    self.body_font > 0.0
      && font_size >= self.body_font * OVERSIZE_RATIO
      && font_size >= self.body_font + OVERSIZE_MIN_EXTRA
  }

  /// `(repeated, anchored)` for one item's precomputed normalised-text key.
  fn repeat_verdict(&self, key: u64) -> (bool, bool) {
    if key == 0 {
      return (false, false);
    }
    match self.verdicts.get(&key) {
      Some(&anchored) => (true, anchored),
      None => (false, false),
    }
  }
}

/// Keyword matching against keywords already passed through [`normalize`].
fn keyword_hit(norm: &str, normalized_keywords: &[String]) -> bool {
  if norm.is_empty() {
    return false;
  }
  normalized_keywords
    .iter()
    .any(|kw| !kw.is_empty() && norm.contains(kw.as_str()))
}

/// Scan the document's positioned text items and classify watermark items.
pub fn scan(items: &[TextItem], opts: &WatermarkOptions) -> WatermarkScan {
  if !opts.enabled || items.is_empty() {
    return WatermarkScan::default();
  }

  // Statistics need a page-ordered view (distinct-page counting and one centre
  // per page). Extractions are already sorted, so the common path borrows the
  // slice directly; only unordered callers pay for a stable sort.
  let stats = if items.windows(2).all(|pair| pair[0].page <= pair[1].page) {
    DocStats::build(items.iter().enumerate(), items.len())
  } else {
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&idx| items[idx].page);
    DocStats::build(order.iter().map(|&idx| (idx, &items[idx])), items.len())
  };

  let keywords: Vec<String> = opts
    .keywords
    .iter()
    .map(|kw| normalize(kw))
    .filter(|kw| !kw.is_empty())
    .collect();
  let has_keywords = !keywords.is_empty();

  let mut scan = WatermarkScan::default();
  let mut seen_texts: HashSet<String> = HashSet::new();

  for (idx, it) in items.iter().enumerate() {
    if !is_candidate(it) {
      continue;
    }
    let pale = is_pale(it.fill_color);
    let oversized = stats.is_oversized(it.font_size);
    let key = stats.keys.get(idx).copied().unwrap_or(0);
    let (repeated, anchored) = stats.repeat_verdict(key);

    // Normalising every item just to test keywords is expensive on a 100 MB
    // document; only do it when keywords are configured or the item is already
    // a hit (to record its text for `strip_markdown`).
    let keyword_norm = has_keywords.then(|| normalize(&it.text));
    let hit = keyword_norm
      .as_ref()
      .is_some_and(|norm| keyword_hit(norm, &keywords)) // R0
      || (axis_distance(it.rotation) > AXIS_TOL_DEG && (pale || oversized || repeated)) // R1
      || (repeated && anchored && (pale || oversized)) // R2
      || (repeated && pale && oversized) // R2b: repeated pale oversized text whose centre shifts between pages (e.g. tiled tiles merged into runs of different length)
      || (is_vertical_or_upside_down(it.rotation) && oversized && pale && repeated) // R3
      || (font_hint(&it.font) && (pale || repeated)); // R4

    if hit {
      scan.drop_indices.insert(idx);
      scan.removed_items += 1;
      scan.removed_chars += it.text.chars().count();
      scan.pages.push(it.page);
      let norm = keyword_norm.unwrap_or_else(|| normalize(&it.text));
      if !norm.is_empty() && seen_texts.insert(norm.clone()) {
        scan.texts.push(norm);
      }
    }
  }
  scan.pages.sort_unstable();
  scan.pages.dedup();
  scan
}

/// Drop the items flagged by [`scan`], keeping the survivors in order with all
/// their metadata intact.
pub fn filter_items(items: &[TextItem], scan: &WatermarkScan) -> Vec<TextItem> {
  if scan.drop_indices.is_empty() {
    return items.to_vec();
  }
  items
    .iter()
    .enumerate()
    .filter(|(idx, _)| !scan.drop_indices.contains(idx))
    .map(|(_, it)| it.clone())
    .collect()
}

/// Strip an ATX heading marker (`#` .. `######`) from a Markdown line.
fn strip_heading_prefix(line: &str) -> &str {
  let hashes = line.bytes().take_while(|&b| b == b'#').count();
  if (1..=6).contains(&hashes) {
    let rest = &line[hashes..];
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
      return rest.trim_start();
    }
  }
  line
}

/// Remove simple Markdown decoration wrapping a whole line (heading marker,
/// matching emphasis / code fences), so a watermark that pdf-inspector's
/// markdown pass promoted to a heading or bold line still matches.
fn strip_line_decoration(line: &str) -> &str {
  let mut body = strip_heading_prefix(line.trim()).trim();
  loop {
    let mut changed = false;
    for marker in ["**", "__", "`", "*", "_"] {
      if body.len() >= marker.len() * 2 && body.starts_with(marker) && body.ends_with(marker) {
        body = body[marker.len()..body.len() - marker.len()].trim();
        changed = true;
        break;
      }
    }
    if !changed {
      return body;
    }
  }
}

/// True when `norm` consists solely of one or more detected watermark texts
/// concatenated together (pdf-inspector can merge adjacent watermark items on
/// one line, e.g. `试用版 SAMPLE CONFIDENTIALCONFIDENTIAL`). Uses word-break DP
/// over short watermark strings so only exact full segmentation matches; any
/// leftover body text keeps the line.
fn is_watermark_only(norm: &str, set: &HashSet<&str>) -> bool {
  if norm.is_empty() {
    return false;
  }
  if set.contains(norm) {
    return true;
  }
  let mut reachable = vec![false; norm.len() + 1];
  reachable[0] = true;
  for i in 0..norm.len() {
    if !reachable[i] || !norm.is_char_boundary(i) {
      continue;
    }
    let rest = &norm[i..];
    for &text in set {
      if !text.is_empty() && rest.starts_with(text) {
        reachable[i + text.len()] = true;
      }
    }
  }
  reachable[norm.len()]
}

/// Strip detected watermark strings from a markdown document.
///
/// * ordinary lines (including headings / emphasis around the whole line)
///   whose normalised content consists only of watermark text are dropped;
/// * GFM table rows: cells whose normalised content consists only of watermark
///   text are cleared; a row that becomes all-empty is dropped; separator rows
///   and rows without a hit stay byte-identical;
/// * code fences are never touched.
pub fn strip_markdown(markdown: &str, texts: &[String]) -> String {
  if texts.is_empty() || markdown.is_empty() {
    return markdown.to_string();
  }
  let set: HashSet<&str> = texts
    .iter()
    .map(|s| s.as_str())
    .filter(|s| !s.is_empty())
    .collect();
  if set.is_empty() {
    return markdown.to_string();
  }

  let mut out: Vec<String> = Vec::new();
  let mut in_fence = false;
  for raw_line in markdown.split('\n') {
    let trimmed = raw_line.trim();
    let is_fence = trimmed.starts_with("```") || trimmed.starts_with("~~~");
    if in_fence {
      out.push(raw_line.to_string());
      if is_fence {
        in_fence = false;
      }
      continue;
    }
    if is_fence {
      in_fence = true;
      out.push(raw_line.to_string());
      continue;
    }
    if is_table_row(trimmed) {
      match strip_table_row(trimmed, &set) {
        RowResult::Keep => out.push(raw_line.to_string()),
        RowResult::Replace(line) => out.push(line),
        RowResult::Drop => {}
      }
      continue;
    }
    let norm = normalize(strip_line_decoration(raw_line));
    if is_watermark_only(&norm, &set) {
      continue;
    }
    out.push(raw_line.to_string());
  }
  out.join("\n")
}

enum RowResult {
  Keep,
  Replace(String),
  Drop,
}

fn is_table_row(trimmed: &str) -> bool {
  trimmed.len() >= 2 && trimmed.starts_with('|') && trimmed.ends_with('|')
}

fn split_cells(trimmed: &str) -> Vec<String> {
  let inner = &trimmed[1..trimmed.len() - 1];
  let mut cells = Vec::new();
  let mut cur = String::new();
  let mut chars = inner.chars();
  while let Some(c) = chars.next() {
    if c == '\\' {
      cur.push(c);
      if let Some(next) = chars.next() {
        cur.push(next);
      }
    } else if c == '|' {
      cells.push(std::mem::take(&mut cur));
    } else {
      cur.push(c);
    }
  }
  cells.push(cur);
  cells
}

fn is_separator_cell(cell: &str) -> bool {
  let t = cell.trim();
  !t.is_empty() && t.contains('-') && t.chars().all(|c| matches!(c, '-' | ':'))
}

fn strip_table_row(trimmed: &str, set: &HashSet<&str>) -> RowResult {
  let mut cells = split_cells(trimmed);
  if cells.iter().all(|c| is_separator_cell(c)) {
    return RowResult::Keep;
  }
  let mut matched = false;
  for cell in &mut cells {
    let norm = normalize(cell);
    if is_watermark_only(&norm, set) {
      *cell = String::new();
      matched = true;
    }
  }
  if !matched {
    return RowResult::Keep;
  }
  if cells.iter().all(|c| c.trim().is_empty()) {
    return RowResult::Drop;
  }
  let mut line = String::from("|");
  for cell in &cells {
    line.push(' ');
    line.push_str(cell.trim());
    line.push_str(" |");
  }
  RowResult::Replace(line)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn item(text: &str, page: u32, x: f32, y: f32) -> TextItem {
    TextItem {
      text: text.to_string(),
      x,
      y,
      width: text.chars().count() as f32 * 6.0,
      height: 12.0,
      font: "BodyFont".to_string(),
      font_tag: "F1".to_string(),
      legacy_symbol_rewrite: false,
      font_size: 12.0,
      page,
      is_bold: false,
      is_italic: false,
      font_weight: None,
      bold_source: None,
      fixed_pitch: None,
      fill_color: Some([0, 0, 0]),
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

  fn with(mut it: TextItem, font_size: f32, rotation: f32, fill: Option<[u8; 3]>) -> TextItem {
    it.font_size = font_size;
    it.height = font_size;
    it.rotation = rotation;
    it.fill_color = fill;
    it
  }

  fn opts() -> WatermarkOptions {
    WatermarkOptions {
      enabled: true,
      keywords: Vec::new(),
    }
  }

  fn gray(v: u8) -> Option<[u8; 3]> {
    Some([v, v, v])
  }

  #[test]
  fn axis_distance_measures_offset_from_axis_multiples() {
    assert_eq!(axis_distance(0.0), 0.0);
    assert_eq!(axis_distance(90.0), 0.0);
    assert_eq!(axis_distance(180.0), 0.0);
    assert_eq!(axis_distance(270.0), 0.0);
    assert!((axis_distance(45.0) - 45.0).abs() < 1e-4);
    assert!((axis_distance(30.0) - 30.0).abs() < 1e-4);
    assert!((axis_distance(358.0) - 2.0).abs() < 1e-4);
  }

  #[test]
  fn disabled_or_empty_yields_empty_scan() {
    let items = vec![with(
      item("CONFIDENTIAL", 1, 100.0, 400.0),
      48.0,
      45.0,
      gray(210),
    )];
    let off = WatermarkOptions {
      enabled: false,
      keywords: vec!["confidential".to_string()],
    };
    let result = scan(&items, &off);
    assert!(result.is_empty());
    assert_eq!(filter_items(&items, &result).len(), 1);
    assert!(scan(&[], &opts()).is_empty());
  }

  #[test]
  fn diagonal_pale_watermark_hits_rule_r1() {
    let items = vec![
      item("normal body text", 1, 72.0, 700.0),
      with(item("内部资料", 1, 100.0, 300.0), 40.0, 45.0, gray(210)),
    ];
    let scan = scan(&items, &opts());
    assert_eq!(scan.drop_indices.len(), 1);
    assert!(scan.drop_indices.contains(&1));
    assert_eq!(scan.pages, vec![1]);
    assert_eq!(scan.texts, vec!["内部资料".to_string()]);
  }

  #[test]
  fn diagonal_body_colour_small_text_is_kept() {
    // e.g. a 45° chart tick label: oblique but normal colour and normal size.
    let items = vec![
      item(
        "ordinary prose that sets the body font size",
        1,
        72.0,
        700.0,
      ),
      with(item("axis label", 1, 100.0, 300.0), 12.0, 45.0, gray(30)),
    ];
    let scan = scan(&items, &opts());
    assert!(scan.is_empty());
  }

  #[test]
  fn repeated_pale_anchored_watermark_hits_rule_r2() {
    let mut items = Vec::new();
    for page in 1..=4u32 {
      items.push(item("body page content", page, 72.0, 700.0));
      items.push(with(
        item("DRAFT", page, 250.0, 400.0),
        12.0,
        0.0,
        gray(200),
      ));
    }
    let scan = scan(&items, &opts());
    assert_eq!(scan.drop_indices.len(), 4);
    assert_eq!(scan.pages, vec![1, 2, 3, 4]);
  }

  #[test]
  fn repeated_pale_oversized_without_anchor_is_dropped_as_r2b() {
    // Tiled watermarks whose runs get merged differently on each page have
    // shifting centres (not anchored) but are still repeated + pale + oversized.
    let mut items = Vec::new();
    for page in 1..=4u32 {
      items.push(item(
        "body page content that keeps the body font size dominant across the whole test document",
        page,
        72.0,
        700.0,
      ));
      items.push(with(
        item(
          "CONFIDENTIALCONFIDENTIAL",
          page,
          14.0,
          100.0 + page as f32 * 80.0,
        ),
        27.0,
        0.0,
        gray(209),
      ));
    }
    let scan = scan(&items, &opts());
    assert_eq!(scan.removed_items, 4);
  }

  #[test]
  fn repeated_but_not_anchored_is_kept() {
    let mut items = Vec::new();
    for page in 1..=4u32 {
      items.push(item("body page content", page, 72.0, 700.0));
      // Same pale text, but at a different vertical position on each page.
      items.push(with(
        item("Note", page, 250.0, 100.0 + page as f32 * 120.0),
        12.0,
        0.0,
        gray(200),
      ));
    }
    let scan = scan(&items, &opts());
    assert!(scan.is_empty());
  }

  #[test]
  fn repetition_below_threshold_is_kept() {
    // 4 pages: needs >= 2 pages (ceil(4*0.5)); appearing once stays.
    let mut items = Vec::new();
    for page in 1..=4u32 {
      items.push(item("body page content", page, 72.0, 700.0));
    }
    items.push(with(item("SAMPLE", 1, 250.0, 400.0), 12.0, 0.0, gray(200)));
    let scan = scan(&items, &opts());
    assert!(scan.is_empty());
  }

  #[test]
  fn repeated_oversized_black_watermark_hits_rule_r2() {
    let mut items = Vec::new();
    for page in 1..=3u32 {
      items.push(item("body page content", page, 72.0, 700.0));
      items.push(with(
        item("CONFIDENTIAL", page, 150.0, 400.0),
        36.0,
        0.0,
        gray(0),
      ));
    }
    let scan = scan(&items, &opts());
    assert_eq!(scan.removed_items, 3);
  }

  #[test]
  fn vertical_pale_oversized_repeated_stamp_hits_rule_r3() {
    let mut items = Vec::new();
    for page in 1..=3u32 {
      items.push(item("body page content", page, 72.0, 700.0));
      items.push(with(
        item("内部文件", page, 20.0, 300.0),
        40.0,
        90.0,
        gray(210),
      ));
    }
    let scan = scan(&items, &opts());
    assert_eq!(scan.removed_items, 3);
  }

  #[test]
  fn watermark_font_name_hits_rule_r4() {
    let items = vec![
      item(
        "ordinary prose that sets the body font size",
        1,
        72.0,
        700.0,
      ),
      {
        let mut it = with(item("ACME CORP", 1, 100.0, 300.0), 12.0, 0.0, gray(200));
        it.font = "ABCDEF+WatermarkSans".to_string();
        it
      },
    ];
    let scan = scan(&items, &opts());
    assert_eq!(scan.drop_indices.len(), 1);
  }

  #[test]
  fn keywords_match_case_insensitively_and_ignore_whitespace() {
    let items = vec![
      item(
        "ordinary prose that sets the body font size",
        1,
        72.0,
        700.0,
      ),
      item("Internal  Draft  Copy", 1, 100.0, 300.0),
    ];
    let o = WatermarkOptions {
      enabled: true,
      keywords: vec!["internaldraft".to_string()],
    };
    let scan = scan(&items, &o);
    assert_eq!(scan.drop_indices.len(), 1);
    assert!(scan.drop_indices.contains(&1));
  }

  #[test]
  fn invisible_text_is_never_treated_as_watermark() {
    let mut ocr_layer = with(item("CONFIDENTIAL", 1, 100.0, 300.0), 40.0, 45.0, gray(220));
    ocr_layer.render_mode = Some(3);
    let items = vec![
      item(
        "ordinary prose that sets the body font size",
        1,
        72.0,
        700.0,
      ),
      ocr_layer,
    ];
    let o = WatermarkOptions {
      enabled: true,
      keywords: vec!["confidential".to_string()],
    };
    assert!(scan(&items, &o).is_empty());
  }

  #[test]
  fn filter_items_drops_only_flagged_indices_and_keeps_order() {
    let items = vec![
      item("a", 1, 0.0, 0.0),
      with(item("mark", 1, 0.0, 0.0), 40.0, 45.0, gray(220)),
      item("b", 1, 0.0, 0.0),
    ];
    let scan = scan(&items, &opts());
    let kept = filter_items(&items, &scan);
    assert_eq!(kept.len(), 2);
    assert_eq!(kept[0].text, "a");
    assert_eq!(kept[1].text, "b");
  }

  #[test]
  fn tiled_watermark_repeated_many_times_per_page_is_dropped_completely() {
    // Regression guard for the per-item anchor check: every occurrence of a
    // tiled watermark used to re-sort the per-page centres, making this
    // O(occurrences × pages log pages). All 2400 tiled items must still drop.
    let mut items = Vec::new();
    for page in 1..=200u32 {
      items.push(item(
        &format!("unique body line for page {page}"),
        page,
        72.0,
        700.0,
      ));
      for row in 0..4 {
        for col in 0..3 {
          items.push(with(
            item(
              "CONFIDENTIAL",
              page,
              100.0 + col as f32 * 120.0,
              120.0 + row as f32 * 150.0,
            ),
            27.0,
            0.0,
            gray(209),
          ));
        }
      }
    }
    let result = scan(&items, &opts());
    assert_eq!(result.removed_items, 200 * 12);
    assert_eq!(result.pages.len(), 200);
    assert_eq!(result.texts, vec!["confidential".to_string()]);
  }

  #[test]
  fn strip_markdown_drops_matching_lines_and_cells_only() {
    let md = "\
line one
CONFIDENTIAL
line two

| Name | Status |
| --- | --- |
| Alice | DRAFT |
| DRAFT | DRAFT |
| Bob | ok |";
    let texts = vec![normalize("CONFIDENTIAL"), normalize("DRAFT")];
    let out = strip_markdown(md, &texts);
    let expected = "\
line one
line two

| Name | Status |
| --- | --- |
| Alice |  |
| Bob | ok |";
    assert_eq!(out, expected);
  }

  #[test]
  fn strip_markdown_leaves_code_fences_alone() {
    let md = "before\n```\nDRAFT\n| DRAFT | x |\n```\nDRAFT";
    let out = strip_markdown(md, &[normalize("DRAFT")]);
    assert_eq!(out, "before\n```\nDRAFT\n| DRAFT | x |\n```");
  }

  #[test]
  fn strip_markdown_is_identity_with_no_texts() {
    let md = "a\n\nDRAFT\n| x |\n| --- |";
    assert_eq!(strip_markdown(md, &[]), md);
  }

  #[test]
  fn strip_markdown_keeps_rows_without_a_hit_byte_identical() {
    let md = "| Name  |  Status |\n| --- | --- |\n| Alice | ok |";
    let out = strip_markdown(md, &[normalize("DRAFT")]);
    assert_eq!(out, md);
  }

  #[test]
  fn strip_markdown_drops_heading_and_concatenated_watermark_lines() {
    // Regression: pdf-inspector promotes oversized watermarks on table pages
    // to headings, and can merge adjacent watermark items into one line.
    let md = "\
      # 内部资料 严禁外传
      ## 仅供内部使用 严禁复制
      ### 机密文件 DRAFT
      #### CONFIDENTIALCONFIDENTIALCONFIDENTIAL
      #### 试用版 SAMPLE CONFIDENTIALCONFIDENTIALCONFIDENTIAL
      #### 试用版 SAMPLE 附注正文
      正文包含内部资料 严禁外传但还有别的内容";
    let texts = vec![
      normalize("CONFIDENTIALCONFIDENTIALCONFIDENTIAL"),
      normalize("内部资料 严禁外传"),
      normalize("仅供内部使用 严禁复制"),
      normalize("试用版 SAMPLE"),
      normalize("机密文件 DRAFT"),
    ];
    let out = strip_markdown(md, &texts);
    assert_eq!(
      out,
      "#### 试用版 SAMPLE 附注正文\n正文包含内部资料 严禁外传但还有别的内容"
    );
  }
}
