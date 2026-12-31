mod core;
mod models;

use std::sync::Mutex;

use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Listener, Manager};

use crate::core::ocr::HybridStore;
use crate::core::snip::{SnipStore, get_window_under_cursor};
use crate::models::{
  AppSettings, ConvertResult, DetectResult, DrawTableRequest, DrawTableResult, ExcludeRegions,
  HybridSessionInfo, ImageTableRequest, ImageTableResult, MdAnalyzeResult, MdExportResult,
  MonitorSnapshot, OcrImageResult, OcrVendorDto, OcrVendorInput, ShotRegion, UsageInput,
  UsageStats,
};

/// Managed tray icon state so we can rebuild it when settings change.
pub struct TrayState(pub Mutex<Option<TrayIcon>>);

impl Default for TrayState {
  fn default() -> Self {
    Self(Mutex::new(None))
  }
}

/// Delay before the background update check fires on startup: late enough to
/// stay clear of the first render and the settings load, early enough to feel
/// instant.
const STARTUP_CHECK_DELAY_SECS: u64 = 3;

/// Create the system tray icon with menu items.
fn setup_tray(app: &tauri::AppHandle) -> Result<TrayIcon, Box<dyn std::error::Error>> {
  let open = MenuItemBuilder::with_id("open", "Open").build(app)?;
  let screenshot = MenuItemBuilder::with_id("screenshot", "Screenshot").build(app)?;
  let quit = MenuItemBuilder::with_id("quit", "Exit").build(app)?;
  let menu = MenuBuilder::new(app)
    .item(&open)
    .item(&screenshot)
    .separator()
    .item(&quit)
    .build()?;

  let icon = app
    .default_window_icon()
    .cloned()
    .ok_or("No default window icon")?;

  let tray = TrayIconBuilder::new()
    .icon(icon)
    .menu(&menu)
    .show_menu_on_left_click(false)
    .tooltip("DocCraft")
    .on_menu_event(|app, event| match event.id().as_ref() {
      "open" => {
        if let Some(window) = app.get_webview_window("main") {
          let _ = window.show();
          let _ = window.set_focus();
        }
        // Let the webview resume work it released while hidden (00024).
        let _ = app.emit("app://resume", ());
      }
      "screenshot" => {
        let app = app.clone();
        tauri::async_runtime::spawn(async {
          crate::core::snip::capture_and_emit(app).await;
        });
      }
      "quit" => {
        app.exit(0);
      }
      _ => {}
    })
    .on_tray_icon_event(|tray, event| {
      if let TrayIconEvent::Click {
        button: MouseButton::Left,
        button_state: MouseButtonState::Up,
        ..
      } = event
      {
        // Left-clicking the tray icon starts a screenshot (same path as the
        // screen-capture hotkey / "Screenshot" menu item).
        let app = tray.app_handle();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
          crate::core::snip::capture_and_emit(app).await;
        });
      }
    })
    .build(app)?;

  Ok(tray)
}

/// Synchronise the tray icon with the persisted setting.
/// Creates the tray if `enabled` and not already present; drops it otherwise.
pub fn update_tray(app: &tauri::AppHandle, enabled: bool) {
  let state = app.state::<TrayState>();
  let mut guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
  if enabled && guard.is_none() {
    match setup_tray(app) {
      Ok(tray) => *guard = Some(tray),
      Err(e) => eprintln!("Failed to create tray icon: {e}"),
    }
  } else if !enabled && guard.is_some() {
    // Dropping the TrayIcon removes it from the system tray.
    *guard = None;
  }
}

/// Classify a PDF without extracting: returns type, confidence and which
/// pages need OCR. The extraction behind `pages_needing_ocr` is cached so a
/// following conversion reuses it.
#[tauri::command]
async fn detect_pdf(path: String) -> Result<DetectResult, String> {
  tauri::async_runtime::spawn_blocking(move || core::convert::detect_pdf(&path))
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// Release the cached full-document extraction for `path` (or any cached
/// document when omitted), called when the frontend deletes / closes a PDF so
/// its memory is returned immediately (docs/design/00024 §5.2).
#[tauri::command]
fn release_pdf_cache(path: Option<String>) {
  core::extract_cache::release(path.as_deref());
}

/// Why the last extraction was not kept in cache (docs/design/00026 P1-7), so
/// the UI can explain that the next conversion will parse the file again.
#[tauri::command]
fn extract_cache_eviction_reason() -> Option<String> {
  core::extract_cache::last_eviction_reason()
}

/// Cooperative cancel tokens for in-flight conversions, keyed by the
/// frontend's per-conversion job id (docs/design/00026 P0-3).
///
/// The token only flips a flag: pdf-inspector's own decode cannot be
/// interrupted, so a cancel during decoding takes effect as soon as that stage
/// returns. Everything after it (per-page rebuild, paragraph pass) stops at the
/// next check.
#[derive(Default, Clone)]
pub struct ConvertCancel(pub std::sync::Arc<Mutex<std::collections::HashSet<String>>>);

impl ConvertCancel {
  fn is_cancelled(&self, job_id: &str) -> bool {
    self
      .0
      .lock()
      .map(|set| set.contains(job_id))
      .unwrap_or(false)
  }

  fn finish(&self, job_id: &str) {
    if let Ok(mut set) = self.0.lock() {
      set.remove(job_id);
    }
  }
}

/// Request cancellation of a conversion started with the same `job_id`. Returns
/// immediately; the conversion stops at its next checkpoint and resolves to
/// `null`.
#[tauri::command]
fn convert_cancel(state: tauri::State<'_, ConvertCancel>, job_id: String) {
  if let Ok(mut set) = state.0.lock() {
    set.insert(job_id);
  }
}

/// Convert a PDF to Markdown locally via pdf-inspector.
///
/// `job_id` (optional) enables soft cancel through [`convert_cancel`] and tags
/// the `convert://progress` events (`{ jobId, stage, current, total }`) that
/// drive the status bar's parse progress. A cancelled conversion resolves to
/// `None`.
#[tauri::command]
async fn convert_pdf(
  app: tauri::AppHandle,
  state: tauri::State<'_, ConvertCancel>,
  path: String,
  page_range: Option<String>,
  exclusions: Option<ExcludeRegions>,
  job_id: Option<String>,
) -> Result<Option<ConvertResult>, String> {
  let settings = core::settings::get_app_settings(&app)?;
  let use_cache = settings.cache_extracted_text;
  let text_separator = settings.text_separator;
  let paragraph_mode = settings.paragraph_mode;
  let strip_watermark = settings.strip_watermark;
  let watermark_keywords = settings.watermark_keywords;
  let single_pass = settings.single_pass_extraction;
  let include_page_markers = settings.include_page_markers;
  let job = job_id.unwrap_or_default();
  let control = ConvertCancel(state.0.clone());
  // A token from an earlier run of the same job id (batch "stop" re-queues an
  // item under its own id) must not cancel this fresh run.
  control.finish(&job);
  tauri::async_runtime::spawn_blocking(move || {
    let cancel_scope = job.clone();
    let cancel_control = control.clone();
    let cancel_flag_control = control.clone();
    let cancel = move || cancel_flag_control.is_cancelled(&cancel_scope);
    let last_emit = std::cell::Cell::new(
      std::time::Instant::now() - std::time::Duration::from_millis(500),
    );
    let progress = {
      let app = app.clone();
      let job = job.clone();
      move |stage: &'static str, current: u32, total: u32| {
        // Stage markers always pass; per-page ticks are throttled to ~10/s so a
        // 3000-page rebuild does not flood the IPC bridge.
        let now = std::time::Instant::now();
        if current > 0 && now.duration_since(last_emit.get()).as_millis() < 100 {
          return;
        }
        last_emit.set(now);
        let _ = app.emit(
          "convert://progress",
          serde_json::json!({
            "jobId": job,
            "stage": stage,
            "current": current,
            "total": total,
          }),
        );
      }
    };
    let run = core::convert::ConvertRun {
      cancel: Some(&cancel),
      progress: Some(&progress),
    };
    let result = core::convert::convert_pdf(
      &path,
      use_cache,
      page_range.as_deref(),
      exclusions.as_ref(),
      &text_separator,
      paragraph_mode,
      strip_watermark,
      &watermark_keywords,
      single_pass,
      include_page_markers,
      &run,
    );
    cancel_control.finish(&job);
    result.map_err(|e| e.to_string())
  })
  .await
  .map_err(|e| e.to_string())?
}

/// Write Markdown content to a user-chosen file path.
#[tauri::command]
async fn export_markdown(path: String, content: String) -> Result<(), String> {
  tauri::async_runtime::spawn_blocking(move || core::convert::export_markdown(&path, &content))
    .await
    .map_err(|e| e.to_string())?
}

/// Begin a hybrid conversion session: text pages are extracted once and kept on
/// the backend; OCR pages are then streamed in one at a time.
#[tauri::command]
async fn hybrid_session_start(
  app: tauri::AppHandle,
  path: String,
  ocr_pages: Vec<u32>,
  page_range: Option<String>,
  exclusions: Option<ExcludeRegions>,
) -> Result<HybridSessionInfo, String> {
  tauri::async_runtime::spawn_blocking(move || {
    let store = app.state::<HybridStore>();
    core::ocr::start_session(
      &app,
      &store,
      &path,
      ocr_pages,
      page_range.as_deref(),
      exclusions.as_ref(),
    )
  })
  .await
  .map_err(|e| e.to_string())?
}

/// Send one rendered page to the OCR provider inside the session. The image is
/// dropped as soon as this returns, so only a single page is in memory.
#[tauri::command]
async fn hybrid_page_ocr(
  app: tauri::AppHandle,
  hybrid_store: tauri::State<'_, HybridStore>,
  session_id: String,
  page: u32,
  image_png: String,
) -> Result<String, String> {
  core::ocr::ocr_page_in_session(&hybrid_store, &session_id, page, &image_png, &app).await
}

/// Reassemble text + OCR pages in document order and discard the session.
#[tauri::command]
async fn hybrid_session_finish(
  app: tauri::AppHandle,
  session_id: String,
) -> Result<ConvertResult, String> {
  tauri::async_runtime::spawn_blocking(move || {
    let store = app.state::<HybridStore>();
    core::ocr::finish_session(&store, &session_id)
  })
  .await
  .map_err(|e| e.to_string())?
}

/// Abandon a session (cancelled / failed before finishing).
#[tauri::command]
async fn hybrid_session_abort(
  state: tauri::State<'_, HybridStore>,
  session_id: String,
) -> Result<(), String> {
  core::ocr::abort_session(&state, &session_id)
}

/// Load OCR vendor configs. API keys are never sent back; only `api_key_set`.
#[tauri::command]
async fn get_ocr_config(app: tauri::AppHandle) -> Result<Vec<OcrVendorDto>, String> {
  core::settings::get_ocr_config(&app)
    .map(|vendors| vendors.into_iter().map(|v| v.to_dto()).collect())
}

/// Persist OCR vendor configs (API keys are protected at rest).
#[tauri::command]
async fn save_ocr_config(
  app: tauri::AppHandle,
  vendors: Vec<OcrVendorInput>,
) -> Result<(), String> {
  core::settings::save_ocr_config(&app, vendors)
}

/// Decrypt and return the stored key for a vendor ("show key" in settings).
#[tauri::command]
async fn reveal_ocr_key(
  app: tauri::AppHandle,
  vendor_id: String,
) -> Result<Option<String>, String> {
  core::settings::api_key_for(&app, &vendor_id)
}

/// Load global app settings (e.g. batch conversion concurrency).
#[tauri::command]
async fn get_app_settings(app: tauri::AppHandle) -> Result<AppSettings, String> {
  core::settings::get_app_settings(&app)
}

/// Persist global app settings, then sync every runtime consumer (screenshot
/// hotkey, tray icon, OCR engine cache). Shared by the `set_app_settings`
/// command and configuration import.
fn apply_app_settings(app: &tauri::AppHandle, settings: AppSettings) -> Result<(), String> {
  let before = core::settings::get_app_settings(app)?;
  core::settings::set_app_settings(app, settings)?;
  let settings_now = core::settings::get_app_settings(app)?;
  // Re-register the global screenshot shortcut only when it changed. The
  // settings page autosaves on every edit, and re-registering on unrelated
  // edits would briefly drop the hotkey - or fail them all when the stored
  // combination is taken by another app.
  if settings_now.screenshot_hotkey != before.screenshot_hotkey {
    core::snip::apply_hotkey(app)?;
  }
  // Sync the tray icon with the new setting.
  if settings_now.enable_tray != before.enable_tray {
    update_tray(app, settings_now.enable_tray);
  }
  // Switching the update source invalidates the cached release check and
  // re-queries the newly selected channel in the background (docs/design/00025).
  if settings_now.update_source != before.update_source {
    core::update::reset_for_source(app);
    let check_app = app.clone();
    tauri::async_runtime::spawn(async move {
      let _ = core::update::check(&check_app, true).await;
    });
  }
  // Inference-parameter changes (model tier / OCR threads)
  // invalidate the resident engines so the next use rebuilds them with the new
  // settings.
  let engine_params_changed = settings_now.ocr_model_size != before.ocr_model_size
    || settings_now.local_ocr_threads != before.local_ocr_threads;
  if engine_params_changed {
    app.state::<core::ocr::OcrEngineCache>().clear();
    app.state::<core::ocr::SnipEngineCache>().clear();
  }
  // Layout-analysis settings (docs/design/00016) invalidate the resident
  // layout engine: selected model or its score threshold changed.
  let layout_params_changed = settings_now.ocr_layout_model != before.ocr_layout_model
    || settings_now.layout_score_threshold != before.layout_score_threshold
    || settings_now.local_ocr_threads != before.local_ocr_threads;
  if layout_params_changed {
    app.state::<core::ocr::LayoutEngineCache>().clear();
  }
  Ok(())
}

/// Persist global app settings.
#[tauri::command]
async fn set_app_settings(app: tauri::AppHandle, settings: AppSettings) -> Result<(), String> {
  apply_app_settings(&app, settings)
}

/// List the layout models discovered under `resources/models/layout/`.
/// Every subdirectory with a valid
/// `layout-meta.json` is returned; `available` tells the settings page
/// whether a usable `model.mnn` is bundled.
#[tauri::command]
fn list_layout_models() -> Vec<core::layout::LayoutModelInfo> {
  core::layout::list_layout_models()
}

/// Append one usage event to the local JSONL stats log (never uploaded).
#[tauri::command]
async fn record_usage(app: tauri::AppHandle, entry: UsageInput) -> Result<(), String> {
  tauri::async_runtime::spawn_blocking(move || core::usage_stats::record_usage(&app, entry))
    .await
    .map_err(|e| e.to_string())?
}

/// Aggregate the local usage log into today / month / total counters.
/// `today` is the frontend-computed local date (`YYYY-MM-DD`).
#[tauri::command]
async fn get_usage_stats(app: tauri::AppHandle, today: String) -> Result<UsageStats, String> {
  tauri::async_runtime::spawn_blocking(move || core::usage_stats::get_usage_stats(&app, &today))
    .await
    .map_err(|e| e.to_string())?
}

/// Delete the local usage log ("clear statistics" in settings).
#[tauri::command]
async fn clear_usage_stats(app: tauri::AppHandle) -> Result<(), String> {
  tauri::async_runtime::spawn_blocking(move || core::usage_stats::clear_usage_stats(&app))
    .await
    .map_err(|e| e.to_string())?
}

/// Export the full configuration (app settings + OCR vendors) to a JSON file.
/// When `include_secrets` is set, API keys are decrypted into **plaintext** -
/// the frontend warns before choosing this option.
#[tauri::command]
async fn export_config(
  app: tauri::AppHandle,
  path: String,
  include_secrets: bool,
) -> Result<usize, String> {
  tauri::async_runtime::spawn_blocking(move || {
    core::config_transfer::export_config(&app, &path, include_secrets)
  })
  .await
  .map_err(|e| e.to_string())?
}

/// Import a previously exported configuration file. Vendors are merged by id
/// (local entries not present in the file are kept); imported settings go
/// through the same side-effect pipeline as a settings save.
#[tauri::command]
async fn import_config(
  app: tauri::AppHandle,
  path: String,
) -> Result<core::config_transfer::ImportResult, String> {
  let imported =
    tauri::async_runtime::spawn_blocking(move || core::config_transfer::parse_import(&path))
      .await
      .map_err(|e| e.to_string())??;

  let mut vendors_imported = 0usize;
  if let Some(vendors) = &imported.ocr_vendors {
    let list = vendors.clone();
    let handle = app.clone();
    vendors_imported = tauri::async_runtime::spawn_blocking(move || {
      core::config_transfer::merge_vendors(&handle, list)
    })
    .await
    .map_err(|e| e.to_string())??;
  }

  let mut settings_applied = false;
  if let Some(settings) = imported.app_settings {
    apply_app_settings(&app, settings)?;
    settings_applied = true;
  }

  Ok(core::config_transfer::ImportResult {
    vendors_imported,
    settings_applied,
  })
}

/// Trigger a release check and return the resulting snapshot. `force` skips
/// the once-per-session guard (the manual header button passes `true`). The
/// automatic startup check is additionally throttled to one attempt per local
/// calendar day. Network / parse failures are reported inside the snapshot,
/// not as errors.
#[tauri::command]
async fn check_for_update(
  app: tauri::AppHandle,
  force: Option<bool>,
) -> Result<core::update::UpdateSnapshot, String> {
  Ok(core::update::check(&app, force.unwrap_or(true)).await)
}

/// Current update snapshot (used for the first frame, before events arrive).
#[tauri::command]
fn get_update_state(app: tauri::AppHandle) -> core::update::UpdateSnapshot {
  core::update::snapshot(&app)
}

/// Download the announced update, verify its signature and install it
/// (docs/design/00021). On Windows the process exits while the installer runs
/// and the new version comes back up by itself, so this call does not return.
#[tauri::command]
async fn update_now(app: tauri::AppHandle) -> Result<core::update::UpdateSnapshot, String> {
  core::update::update_now(app).await
}

/// Stop reminding about one version until something newer is published.
#[tauri::command]
fn skip_update_version(
  app: tauri::AppHandle,
  version: String,
) -> Result<core::update::UpdateSnapshot, String> {
  core::update::skip_version(&app, version)
}

/// Clear the skipped version so it shows up again (settings page).
#[tauri::command]
fn clear_skipped_version(app: tauri::AppHandle) -> Result<core::update::UpdateSnapshot, String> {
  core::update::clear_skipped_version(&app)
}

/// Consume the pending "you just updated" notice, if any (pull-based so it
/// cannot race the frontend's listener registration).
#[tauri::command]
fn take_version_notice(app: tauri::AppHandle) -> Option<core::update::VersionNotice> {
  core::update::take_version_notice(&app)
}

/// One-shot first-launch prompt: true when this process is the first launch
/// after install and the PP-OCR tier selected for the local engine
/// (`ocrModelSize`) is not installed yet. Consumes the first-run flag, so a
/// second call (or a later launch) returns false.
#[tauri::command]
fn take_first_run_ocr_prompt(app: tauri::AppHandle) -> bool {
  let first_run = app
    .state::<core::model_files::FirstRunState>()
    .take();
  first_run && !core::model_files::ocr_model_installed(&app)
}

/// Every downloadable model group with its on-disk state (settings → Models).
#[tauri::command]
fn list_models(app: tauri::AppHandle) -> core::model_files::ModelsSnapshot {
  core::model_files::snapshot(&app)
}

/// Download every file of one model group from ModelScope, verifying size and
/// SHA-256 before a file is put in place (docs/design/00022).
#[tauri::command]
async fn download_models(
  app: tauri::AppHandle,
  group: String,
) -> Result<core::model_files::ModelsSnapshot, String> {
  core::model_files::download_group(app, group).await
}

/// Import model files the user dropped in or picked (verified the same way).
#[tauri::command]
async fn add_local_models(
  app: tauri::AppHandle,
  paths: Vec<String>,
) -> Result<core::model_files::LocalImportResult, String> {
  tauri::async_runtime::spawn_blocking(move || core::model_files::add_local(&app, paths))
    .await
    .map_err(|e| e.to_string())?
}

/// Convert one standalone image file (PNG / JPEG) to Markdown via the OCR
/// engine selected by the current mode.
#[tauri::command]
async fn ocr_image_to_md(app: tauri::AppHandle, path: String) -> Result<OcrImageResult, String> {
  core::ocr::convert_image_to_md(&app, &path).await
}

/// Freeze every monitor into a snapshot for region selection. Hides the main
/// window; the follow-up `screenshot_ocr` / `screenshot_cancel` restores it.
#[tauri::command]
async fn screenshot_begin(app: tauri::AppHandle) -> Result<Vec<MonitorSnapshot>, String> {
  core::snip::begin_screenshot(&app).await
}

/// Recognize the selected monitor region and finish the snip session: cached
/// snapshots are dropped and the main window is restored either way.
#[tauri::command]
async fn screenshot_ocr(
  app: tauri::AppHandle,
  region: ShotRegion,
) -> Result<OcrImageResult, String> {
  let result = core::snip::screenshot_ocr(&app, region).await;
  core::snip::end_screenshot_session(&app);
  result
}

/// Cancel an in-progress snip session (Esc / overlay closed).
#[tauri::command]
async fn screenshot_cancel(app: tauri::AppHandle) -> Result<(), String> {
  core::snip::end_screenshot_session(&app);
  Ok(())
}

/// Turn off Windows DWM show/hide transitions for the calling window.
///
/// The snip overlay and result popup are frameless transparent windows that
/// are shown / hidden repeatedly; with the system "animate windows" setting on,
/// ShowWindow fades or slides them, most visibly when a snip is cancelled and
/// the full-screen overlay fades away. `DWMWA_TRANSITIONS_FORCEDISABLED`
/// disables those per-window transitions without touching global system
/// settings. No-op on non-Windows platforms.
#[tauri::command]
fn disable_window_animations(window: tauri::WebviewWindow) -> Result<(), String> {
  #[cfg(target_os = "windows")]
  {
    use windows_sys::Win32::Graphics::Dwm::{
      DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute,
    };
    let hwnd = window.hwnd().map_err(|e| e.to_string())?;
    let disabled: i32 = 1;
    let hr = unsafe {
      DwmSetWindowAttribute(
        hwnd.0 as *mut std::ffi::c_void,
        DWMWA_TRANSITIONS_FORCEDISABLED as u32,
        &disabled as *const i32 as *const std::ffi::c_void,
        std::mem::size_of::<i32>() as u32,
      )
    };
    if hr < 0 {
      return Err(format!("DwmSetWindowAttribute failed: {hr:#x}"));
    }
  }
  #[cfg(not(target_os = "windows"))]
  {
    let _ = window;
  }
  Ok(())
}

/// Extract a GFM table from an image using OCR + user-drawn vertical lines.
#[tauri::command]
async fn ocr_image_table(
  app: tauri::AppHandle,
  request: ImageTableRequest,
) -> Result<ImageTableResult, String> {
  core::snip::ocr_image_table(&app, request).await
}

/// Analyze a Markdown file and return every table it contains (for preview).
#[tauri::command]
async fn analyze_markdown(path: String) -> Result<MdAnalyzeResult, String> {
  tauri::async_runtime::spawn_blocking(move || core::md_to_xlsx::analyze_markdown(&path))
    .await
    .map_err(|e| e.to_string())?
}

/// Export the Markdown content of a file (tables only, or the whole document)
/// into a `.xlsx` workbook.
#[tauri::command]
async fn export_markdown_tables(
  app: tauri::AppHandle,
  md_path: String,
  xlsx_path: String,
) -> Result<MdExportResult, String> {
  tauri::async_runtime::spawn_blocking(move || {
    let settings = core::settings::get_app_settings(&app)?;
    let tables_only = settings.excel_tables_only;
    let strip_md = settings.strip_md_syntax;
    let write_numeric = settings.write_numeric;
    core::md_to_xlsx::export_markdown_tables(
      &md_path,
      &xlsx_path,
      tables_only,
      strip_md,
      write_numeric,
    )
  })
  .await
  .map_err(|e| e.to_string())?
}

/// Extract tables from a PDF based on user-drawn lines.
///
/// When the request carries rendered page images, the OCR fallback selected
/// by the current mode is prepared: local PaddleOCR for `forceLocal` /
/// `nonTextLocal`, remote AI vision for `forceAi` / `nonTextAi`, nothing for
/// `disabled`. Missing local models or an unconfigured provider degrade the
/// extraction to text-only instead of failing.
#[tauri::command]
async fn extract_draw_table(
  app: tauri::AppHandle,
  path: String,
  draw_data: DrawTableRequest,
) -> Result<DrawTableResult, String> {
  tauri::async_runtime::spawn_blocking(move || {
    let settings = core::settings::get_app_settings(&app)?;
    let use_cache = settings.cache_extracted_text;
    let text_separator = settings.text_separator;
    let paragraph_mode = settings.paragraph_mode;
    let (local, remote) = resolve_draw_ocr(&app, &draw_data)?;
    let remote_prompt = core::ocr::effective_draw_table_prompt(&app)?;
    let force_ocr = settings.ocr_mode.is_force();
    let engines = core::line_draw::DrawOcrEngines {
      local: local.as_ref(),
      remote: remote.as_ref(),
      remote_prompt: &remote_prompt,
      force_ocr,
    };
    let watermark_opts = core::watermark::WatermarkOptions {
      enabled: settings.strip_watermark,
      keywords: settings.watermark_keywords,
    };
    core::line_draw::extract_tables_from_draw_lines(
      &path,
      &draw_data,
      use_cache,
      settings.single_pass_extraction,
      Some(&engines),
      &text_separator,
      paragraph_mode,
      &watermark_opts,
    )
  })
  .await
  .map_err(|e| e.to_string())?
}

/// Extract tables from user-drawn lines and merge them into an existing Markdown document.
#[tauri::command]
async fn extract_draw_table_to_markdown(
  app: tauri::AppHandle,
  path: String,
  draw_data: DrawTableRequest,
  existing_markdown: Option<String>,
) -> Result<String, String> {
  tauri::async_runtime::spawn_blocking(move || {
    let settings = core::settings::get_app_settings(&app)?;
    let use_cache = settings.cache_extracted_text;
    let text_separator = settings.text_separator;
    let paragraph_mode = settings.paragraph_mode;
    let (local, remote) = resolve_draw_ocr(&app, &draw_data)?;
    let remote_prompt = core::ocr::effective_draw_table_prompt(&app)?;
    let force_ocr = settings.ocr_mode.is_force();
    let engines = core::line_draw::DrawOcrEngines {
      local: local.as_ref(),
      remote: remote.as_ref(),
      remote_prompt: &remote_prompt,
      force_ocr,
    };
    let watermark_opts = core::watermark::WatermarkOptions {
      enabled: settings.strip_watermark,
      keywords: settings.watermark_keywords,
    };
    core::line_draw::extract_tables_and_merge(
      &path,
      &draw_data,
      existing_markdown.as_deref(),
      use_cache,
      settings.single_pass_extraction,
      Some(&engines),
      &text_separator,
      paragraph_mode,
      &watermark_opts,
      settings.include_page_markers,
    )
  })
  .await
  .map_err(|e| e.to_string())?
}

/// Resolve the OCR engines for a draw-table request based on the user's
/// selected mode. Returns `(local_engine, remote_provider)`; both are `None`
/// unless page images are attached to the request.
fn resolve_draw_ocr(
  app: &tauri::AppHandle,
  draw_data: &DrawTableRequest,
) -> Result<
  (
    Option<core::ocr::LocalOcrEngine>,
    Option<core::ocr::RemoteOcrProvider>,
  ),
  String,
> {
  use crate::models::OcrMode;

  if !draw_data
    .page_images
    .as_ref()
    .is_some_and(|imgs| !imgs.is_empty())
  {
    return Ok((None, None));
  }

  let mode = core::settings::get_app_settings(app)?.ocr_mode;
  match mode {
    OcrMode::ForceLocal | OcrMode::NonTextLocal => {
      Ok((core::ocr::create_local_ocr_engine(app).ok(), None))
    }
    OcrMode::ForceAi | OcrMode::NonTextAi => Ok((None, core::ocr::resolve_remote_provider(app)?)),
    OcrMode::Disabled => Ok((None, None)),
  }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
  tauri::Builder::default()
    .manage(HybridStore::default())
    .manage(SnipStore::default())
    .manage(crate::core::snip::SnipHotkey::default())
    .manage(core::ocr::OcrEngineCache::default())
    .manage(core::ocr::SnipEngineCache::default())
    .manage(core::ocr::LayoutEngineCache::default())
    .manage(TrayState::default())
    .manage(core::update::UpdateState::default())
    .manage(core::update::VersionNoticeState::default())
    .manage(core::model_files::ModelsState::default())
    .manage(core::model_files::FirstRunState::default())
    .manage(ConvertCancel::default())
    .plugin(tauri_plugin_opener::init())
    .plugin(tauri_plugin_dialog::init())
    .plugin(tauri_plugin_clipboard_manager::init())
    // Signed auto-updates: the check/download/install APIs are driven from
    // `core::update`, never from the webview, so no `updater:*` capability is
    // granted.
    .plugin(tauri_plugin_updater::Builder::new().build())
    .plugin(
      tauri_plugin_global_shortcut::Builder::new()
        .with_handler(|app, _shortcut, event| {
          use tauri_plugin_global_shortcut::ShortcutState;
          if event.state() == ShortcutState::Pressed {
            let app = app.clone();
            tauri::async_runtime::spawn(async {
              crate::core::snip::capture_and_emit(app).await;
            });
          }
        })
        .build(),
    )
    .setup(|app| {
      // Flatten the legacy `doccraft_resources/` layout before anything reads
      // settings or models. Idempotent and additive - it never overwrites or deletes anything.
      crate::core::migrate::migrate_once();
      // Remember the version we started with so a completed manual upgrade can
      // be announced once on the next launch.
      let first_run = crate::core::update::record_run_version(app.handle());
      // First launch after install: remember it so the frontend can prompt
      // once when the local PP-OCR models are not installed yet.
      app
        .state::<core::model_files::FirstRunState>()
        .set(first_run);
      let handle = app.handle().clone();
      if let Err(e) = crate::core::snip::apply_hotkey(&handle) {
        eprintln!("Failed to register screenshot hotkey: {e}");
      }
      // Listen for the button-click capture trigger (same as the hotkey path).
      let handle = app.handle().clone();
      app.listen("snip:capture", move |_| {
        let h = handle.clone();
        tauri::async_runtime::spawn(async move {
          crate::core::snip::capture_and_emit(h).await;
        });
      });
      // Create the system tray icon if enabled by settings.
      match crate::core::settings::get_app_settings(app.handle()) {
        Ok(settings) => {
          if settings.enable_tray {
            update_tray(app.handle(), true);
          }
        }
        Err(e) => eprintln!("Failed to load settings for tray icon: {e}"),
      }
      // When the tray is enabled, closing the window hides it to the tray
      // instead of quitting the app. The tray "Exit" menu calls app.exit(0)
      // to fully terminate.
      if let Some(window) = app.get_webview_window("main") {
        let app_handle = app.handle().clone();
        window.on_window_event(move |event| match event {
          tauri::WindowEvent::CloseRequested { api, .. } => {
            // Check if tray is still enabled.
            let tray_active = app_handle
              .state::<TrayState>()
              .0
              .lock()
              .unwrap_or_else(|e| e.into_inner())
              .is_some();
            if tray_active {
              api.prevent_close();
              // Hidden to tray: release working-set caches and tell the
              // webview to drop its PDF preview before hiding (00024).
              core::memory::release_working_memory(&app_handle);
              let _ = app_handle.emit("app://suspend", ());
              if let Some(w) = app_handle.get_webview_window("main") {
                let _ = w.hide();
              }
            }
            // If tray is not active, let the window close normally.
          }
          tauri::WindowEvent::Focused(true) => {
            let _ = app_handle.emit("app://resume", ());
          }
          _ => {}
        });
      }
      // Startup update check: delayed and off the render path, so the first
      // frame never waits on DNS/TLS. The check only
      // reports - installing is a manual, user-driven step.
      let check_handle = app.handle().clone();
      std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(STARTUP_CHECK_DELAY_SECS));
        tauri::async_runtime::block_on(async move {
          crate::core::update::startup_check(check_handle).await;
        });
      });
      Ok(())
    })
    .invoke_handler(tauri::generate_handler![
      detect_pdf,
      release_pdf_cache,
      extract_cache_eviction_reason,
      convert_pdf,
      convert_cancel,
      hybrid_session_start,
      hybrid_page_ocr,
      hybrid_session_finish,
      hybrid_session_abort,
      export_markdown,
      get_ocr_config,
      save_ocr_config,
      reveal_ocr_key,
      get_app_settings,
      set_app_settings,
      list_layout_models,
      record_usage,
      get_usage_stats,
      clear_usage_stats,
      export_config,
      import_config,
      check_for_update,
      get_update_state,
      update_now,
      skip_update_version,
      clear_skipped_version,
      take_version_notice,
      take_first_run_ocr_prompt,
      list_models,
      download_models,
      add_local_models,
      analyze_markdown,
      export_markdown_tables,
      ocr_image_to_md,
      screenshot_begin,
      disable_window_animations,
      screenshot_ocr,
      screenshot_cancel,
      ocr_image_table,
      get_window_under_cursor,
      extract_draw_table,
      extract_draw_table_to_markdown
    ])
    .run(tauri::generate_context!())
    .expect("error while running tauri application");
}
