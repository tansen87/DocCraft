//! Minimal page-level parallelism for the CPU-bound rebuild stages
//! (docs/design/00026 P2-10).
//!
//! After the single-pass extraction (P1) all the input is in memory: per-page
//! item slices, no IO, no locks. Rebuilding a page - grouping items into visual
//! lines, measuring cells, emitting markdown - is pure CPU and completely
//! independent of other pages, so the work shards cleanly across threads.
//!
//! This deliberately uses `std::thread::scope` instead of a thread pool: the
//! calls are short-lived, always bounded by the worker count, and the scoped
//! threads borrow `&[TextItem]` without cloning or `Arc`.
//!
//! Determinism: results are written into a preallocated slot per page and the
//! output order is the page order, so the markdown never depends on which thread
//! finished first.

/// Above this many pages sharding pays for the thread spawn (a scan takes ~10 µs
/// per page, so 16 pages is already worth it).
const MIN_PARALLEL_PAGES: u32 = 16;
/// Cap so a 64-core machine does not spawn 64 threads for a 300-page document.
const MAX_WORKERS: usize = 8;

/// Number of workers to use for `page_count` pages (1 = run inline).
pub fn worker_count(page_count: u32) -> usize {
  if page_count < MIN_PARALLEL_PAGES {
    return 1;
  }
  let available = std::thread::available_parallelism()
    .map(|n| n.get())
    .unwrap_or(1);
  available.min(MAX_WORKERS).max(1)
}

/// Run `f(page)` for every page in `1..=page_count`, in parallel when it pays
/// off, and return the results in page order.
pub fn map_pages<T, F>(page_count: u32, f: F) -> Vec<T>
where
  T: Send,
  F: Fn(u32) -> T + Sync,
{
  let workers = worker_count(page_count);
  if workers <= 1 || page_count == 0 {
    return (1..=page_count).map(f).collect();
  }

  let mut slots: Vec<Option<T>> = (0..page_count).map(|_| None).collect();
  let chunk = page_count.div_ceil(workers as u32);

  std::thread::scope(|scope| {
    for (index, slot) in slots.chunks_mut(chunk as usize).enumerate() {
      let first = index as u32 * chunk + 1;
      let last = (first + chunk - 1).min(page_count);
      let f = &f;
      scope.spawn(move || {
        for (offset, cell) in slot.iter_mut().enumerate() {
          let page = first + offset as u32;
          if page > last {
            break;
          }
          *cell = Some(f(page));
        }
      });
    }
  });

  slots
    .into_iter()
    .map(|cell| cell.expect("every page in 1..=page_count is filled"))
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn map_pages_preserves_order_for_small_documents() {
    let values = map_pages(5, |page| page * 10);
    assert_eq!(values, vec![10, 20, 30, 40, 50]);
  }

  #[test]
  fn map_pages_preserves_order_across_workers() {
    let values = map_pages(100, |page| page);
    assert_eq!(values, (1..=100).collect::<Vec<_>>());
  }

  #[test]
  fn map_pages_handles_empty_and_single_page() {
    assert!(map_pages(0, |page| page).is_empty());
    assert_eq!(map_pages(1, |page| page), vec![1]);
  }

  #[test]
  fn worker_count_is_bounded() {
    assert_eq!(worker_count(0), 1);
    assert_eq!(worker_count(1), 1);
    assert!(worker_count(4000) <= MAX_WORKERS);
  }
}