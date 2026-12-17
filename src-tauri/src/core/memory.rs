//! Working-memory release helpers (docs/design/00024).
//!
//! Hiding the main window to the tray must return the memory held by the
//! document extraction cache, the resident OCR / layout engines and cached
//! screenshot frames. Every cache here is rebuilt lazily on next use, so
//! clearing them has no functional side effect beyond a one-time reload cost.

use tauri::{AppHandle, Manager};

/// Release every working-set cache. Idempotent; safe to call from window
/// event handlers.
pub fn release_working_memory(app: &AppHandle) {
  // Document extraction cache (the big one: TextItems + per-page markdown).
  crate::core::extract_cache::clear();
  // Resident local OCR / layout models + inference buffers.
  if let Some(cache) = app.try_state::<crate::core::ocr::OcrEngineCache>() {
    cache.clear();
  }
  if let Some(cache) = app.try_state::<crate::core::ocr::SnipEngineCache>() {
    cache.clear();
  }
  if let Some(cache) = app.try_state::<crate::core::ocr::LayoutEngineCache>() {
    cache.clear();
  }
  // Cached raw monitor frames from an unfinished screenshot capture.
  if let Some(store) = app.try_state::<crate::core::snip::SnipStore>() {
    store
      .0
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .clear();
  }
  #[cfg(target_os = "windows")]
  trim_working_set();
}

/// Ask Windows to page out the now-unused pages so the working set reported by
/// Task Manager drops immediately instead of waiting for memory pressure.
#[cfg(target_os = "windows")]
fn trim_working_set() {
  use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
  // SAFETY: GetCurrentProcess returns a pseudo-handle for this process (no
  // ownership); SetProcessWorkingSetSize with (-1, -1) is a documented trim.
  unsafe {
    let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
  }
}