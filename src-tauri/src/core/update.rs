//! Release check + signed auto-update (docs/design/00021_auto-download-install.md).
//!
//! Two responsibilities, both driven from here so the frontend never touches
//! network or installer APIs:
//!
//! 1. **Report** - a release check runs at most once per local calendar day,
//!    ~3s after the first launch of that day, on a background thread
//!    (`lib.rs`), and pushes [`UpdateSnapshot`]s over `update://state`.
//!    Launching the app again later the same day skips the request.
//!    Available updates surface as a green dot.
//! 2. **Apply** - `update_now` downloads the installer announced by the GitHub
//!    release manifest and installs it. The package is verified against the
//!    minisign public key baked into `tauri.conf.json`; `Update::download`
//!    refuses to return bytes that fail verification.
//!
//! Everything is best-effort: check failures degrade to `snapshot.error`
//! (surfaced only for a manual action) and nothing is downloaded or executed
//! without an explicit user click.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
#[cfg(not(windows))]
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::core::settings;
use crate::models::UpdateSource;

/// Release page opened by the dialog's manual-download fallback (GitHub).
pub const RELEASE_PAGE_URL: &str = "https://github.com/tansen87/DocCraft/releases/latest";
/// Gitee release page used when the selected update source is Gitee.
const GITEE_RELEASE_PAGE_URL: &str = "https://gitee.com/tansen87/DocCraft/releases/latest";
/// Gitee API: newest published release (assets include latest.json).
const GITEE_LATEST_API: &str =
  "https://gitee.com/api/v5/repos/tansen87/DocCraft/releases/latest";

/// Cap on the manifest / download requests (the plugin sets no default).
const HTTP_TIMEOUT_SECS: u64 = 10;

/// Event carrying the full [`UpdateSnapshot`].
const STATE_EVENT: &str = "update://state";

/// Minimum gap between download progress events, so a fast download cannot
/// flood the webview with IPC messages.
const PROGRESS_THROTTLE_MS: u64 = 250;

/// Update manifest consumed by the plugin - mirrors
/// `tauri.conf.json > plugins.updater.endpoints` (only used in error messages).
const ENDPOINT: &str =
  "https://github.com/tansen87/DocCraft/releases/latest/download/latest.json";

/// Machine-readable error kinds the frontend can localise. Anything unknown is
/// reported verbatim.
const KIND_NO_MANIFEST: &str = "noManifest";
const KIND_NETWORK: &str = "network";

/// Phases the UI switches on.
const PHASE_IDLE: &str = "idle";
const PHASE_CHECKING: &str = "checking";
const PHASE_AVAILABLE: &str = "available";
const PHASE_DOWNLOADING: &str = "downloading";
const PHASE_INSTALLING: &str = "installing";
const PHASE_SKIPPED: &str = "skipped";
const PHASE_ERROR: &str = "error";

/// Snapshot of the updater state, pushed to the frontend as a whole.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSnapshot {
  /// One of the `PHASE_*` values.
  pub phase: String,
  /// Version currently running.
  pub current_version: String,
  /// Version announced by the newest published release.
  pub version: Option<String>,
  /// Release publish date (`YYYY-MM-DD`), when the manifest reports one.
  pub date: Option<String>,
  /// Release notes markdown.
  pub notes: Option<String>,
  /// GitHub release page - the manual fallback entry point.
  pub release_url: String,
  /// Error text; only surfaced for an explicit (manual) action.
  pub error: Option<String>,
  /// Machine-readable error kind (`noManifest` / `network`) so the UI can show
  /// a localised, actionable message instead of the plugin's wording.
  pub error_kind: Option<String>,
  /// Bytes fetched so far (download phase only).
  pub downloaded_bytes: u64,
  /// Total size, when the server reports `Content-Length`.
  pub total_bytes: Option<u64>,
  /// Whether this installation can replace itself in place. False when the
  /// executable sits in a protected location (the UI then offers the manual
  /// download instead of a button that is bound to fail).
  pub auto_install: bool,
}

impl UpdateSnapshot {
  fn new(
    current_version: String,
    phase: &str,
    auto_install: bool,
    source: UpdateSource,
  ) -> Self {
    Self {
      phase: phase.to_string(),
      current_version,
      version: None,
      date: None,
      notes: None,
      release_url: release_page_url(source).to_string(),
      error: None,
      error_kind: None,
      downloaded_bytes: 0,
      total_bytes: None,
      auto_install,
    }
  }
}

fn release_page_url(source: UpdateSource) -> &'static str {
  match source {
    UpdateSource::GitHub => RELEASE_PAGE_URL,
    UpdateSource::Gitee => GITEE_RELEASE_PAGE_URL,
  }
}

fn update_source(app: &AppHandle) -> UpdateSource {
  settings::get_app_settings(app)
    .map(|s| s.update_source)
    .unwrap_or_default()
}

fn endpoint_label(source: UpdateSource) -> &'static str {
  match source {
    UpdateSource::GitHub => ENDPOINT,
    UpdateSource::Gitee => GITEE_LATEST_API,
  }
}

/// Managed state: last snapshot, the announced update and the busy flag.
pub struct UpdateState(Mutex<UpdateStateInner>);

#[derive(Default)]
struct UpdateStateInner {
  snapshot: Option<UpdateSnapshot>,
  /// A check already ran (or the startup check was skipped/disabled) this
  /// session, so non-forced calls return the cached snapshot.
  checked: bool,
  /// A check request is in flight (single-flight guard).
  in_flight: bool,
  /// A download/install is running.
  busy: bool,
  /// Last announced update, reused when the user clicks "update now".
  update: Option<Update>,
}

impl Default for UpdateState {
  fn default() -> Self {
    Self(Mutex::new(UpdateStateInner::default()))
  }
}

fn current_version(app: &AppHandle) -> String {
  app.package_info().version.to_string()
}

/// `path` is `prefix` itself or lives below it, compared case-insensitively on
/// whole path segments (mirrors the installer guard in `installer-hooks.nsh`;
/// `C:\Program FilesX` must not match `C:\Program Files`).
fn path_is_inside(path: &Path, prefix: &str) -> bool {
  if prefix.is_empty() {
    return false;
  }
  let path = path.to_string_lossy().replace('/', "\\").to_lowercase();
  let prefix = prefix.replace('/', "\\").to_lowercase();
  path == prefix
    || (path.starts_with(&prefix) && path.as_bytes().get(prefix.len()) == Some(&b'\\'))
}

/// Whether the running executable can be replaced in place: the directory must
/// be writable and outside the locations Windows reserves for elevation (the
/// installer is per-user and cannot request admin - docs/design/00020 §3.3.3).
fn install_dir_writable() -> bool {
  let dir = crate::core::install_dir();

  #[cfg(windows)]
  {
    for var in ["ProgramFiles", "ProgramFiles(x86)", "windir", "ProgramData"] {
      if let Some(prefix) = std::env::var_os(var) {
        if path_is_inside(&dir, &prefix.to_string_lossy()) {
          return false;
        }
      }
    }
  }

  // A write probe is the only check that also covers read-only mounts and
  // per-directory ACLs.
  let probe = dir.join(".doccraft-write-test");
  match std::fs::write(&probe, b"ok") {
    Ok(()) => {
      let _ = std::fs::remove_file(&probe);
      true
    }
    Err(_) => false,
  }
}

/// Snapshot stored in state, falling back to a fresh idle one.
pub fn snapshot(app: &AppHandle) -> UpdateSnapshot {
  let state = app.state::<UpdateState>();
  let guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
  guard.snapshot.clone().unwrap_or_else(|| {
    UpdateSnapshot::new(
      current_version(app),
      PHASE_IDLE,
      install_dir_writable(),
      update_source(app),
    )
  })
}

/// Forget the cached check result after the user switches update source, so
/// the next (automatic) check queries the newly selected channel.
pub fn reset_for_source(app: &AppHandle) {
  {
    let state = app.state::<UpdateState>();
    let mut guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
    guard.snapshot = None;
    guard.checked = false;
    guard.update = None;
  }
  let snap = UpdateSnapshot::new(
    current_version(app),
    PHASE_IDLE,
    install_dir_writable(),
    update_source(app),
  );
  store(app, snap);
}

fn store(app: &AppHandle, snapshot: UpdateSnapshot) -> UpdateSnapshot {
  {
    let state = app.state::<UpdateState>();
    let mut guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
    guard.snapshot = Some(snapshot.clone());
  }
  emit_state(app, &snapshot);
  snapshot
}

/// Push the snapshot to the main window. Skipped while the window is hidden
/// (the frontend re-reads `get_update_state` when it needs the current value).
fn emit_state(app: &AppHandle, snapshot: &UpdateSnapshot) {
  if let Some(window) = app.get_webview_window("main") {
    if window.is_visible().unwrap_or(true) {
      let _ = window.emit(STATE_EVENT, snapshot.clone());
    }
  }
}

/// Today's local calendar date as `YYYY-MM-DD`. Windows reads the system
/// local time directly (no extra dependency); other platforms fall back to
/// the UTC date derived from the Unix clock.
fn local_date() -> String {
  #[cfg(windows)]
  {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let mut st = SYSTEMTIME::default();
    // SAFETY: `st` is a valid, writable SYSTEMTIME for the duration of the call.
    unsafe { GetLocalTime(&mut st) };
    format!("{:04}-{:02}-{:02}", st.wYear, st.wMonth, st.wDay)
  }
  #[cfg(not(windows))]
  {
    let secs = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map(|d| d.as_secs() as i64)
      .unwrap_or(0);
    date_from_unix_utc(secs)
  }
}

/// `YYYY-MM-DD` of a Unix timestamp interpreted as UTC (Howard Hinnant's
/// civil-from-days algorithm).
#[cfg(any(not(windows), test))]
fn date_from_unix_utc(secs: i64) -> String {
  format_civil_days(secs.div_euclid(86_400))
}

/// Days since 1970-01-01 → `YYYY-MM-DD`.
#[cfg(any(not(windows), test))]
fn format_civil_days(days: i64) -> String {
  let z = days + 719_468;
  let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
  let doe = z - era * 146_097; // [0, 146096]
  let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
  let y = yoe + era * 400;
  let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
  let mp = (5 * doy + 2) / 153; // [0, 11]
  let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
  let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
  let y = if m <= 2 { y + 1 } else { y };
  format!("{y:04}-{m:02}-{d:02}")
}

/// Mark this session's automatic check as resolved without touching the
/// network, so any non-forced `check` returns the cached snapshot.
fn mark_checked(app: &AppHandle) {
  let state = app.state::<UpdateState>();
  let mut guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
  guard.checked = true;
}

/// Startup path: honour `autoCheckUpdate` and run the automatic check at most
/// once per local calendar day. The date of the last automatic attempt is
/// persisted as `lastAutoCheckDate`, so relaunching the app later the same
/// day skips the request; a new day (or a failed settings load) checks again.
pub async fn startup_check(app: AppHandle) {
  let mut settings = settings::get_app_settings(&app).unwrap_or_default();
  if !settings.auto_check_update {
    mark_checked(&app);
    return;
  }
  let today = local_date();
  if settings.last_auto_check_date == today {
    mark_checked(&app);
    return;
  }
  // Record the day before sending the request: an offline / failed attempt
  // still counts as the day's one automatic check (manual checks stay
  // available from the header button).
  settings.last_auto_check_date = today;
  if let Err(e) = settings::set_app_settings(&app, settings) {
    eprintln!("Failed to record the last automatic update check date: {e}");
  }
  let _ = check(&app, false).await;
}

/// Failure of an update fetch: either the updater plugin's error (GitHub, or
/// the Gitee manifest fetched through the plugin) or our own Gitee API error.
enum FetchError {
  Plugin(tauri_plugin_updater::Error),
  Gitee { message: String, kind: Option<String> },
}

impl From<tauri_plugin_updater::Error> for FetchError {
  fn from(error: tauri_plugin_updater::Error) -> Self {
    Self::Plugin(error)
  }
}

#[derive(Debug, serde::Deserialize)]
struct GiteeRelease {
  #[serde(default)]
  assets: Vec<GiteeAsset>,
}

#[derive(Debug, serde::Deserialize)]
struct GiteeAsset {
  #[serde(default)]
  name: String,
  #[serde(default)]
  browser_download_url: String,
}

/// Resolve the updater manifest (`latest.json`) attached to the newest Gitee
/// release. Gitee has no `releases/latest/download` alias, so the release is
/// looked up through the public API first and its latest.json asset URL is
/// handed to the plugin, which then handles version comparison and the
/// minisign-verified download exactly like the GitHub source.
async fn gitee_manifest_url() -> Result<tauri::Url, FetchError> {
  let network_error = |message: String| FetchError::Gitee {
    message,
    kind: Some(KIND_NETWORK.to_string()),
  };
  let client = reqwest::Client::builder()
    .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
    .user_agent("DocCraft-Updater")
    .build()
    .map_err(|e| network_error(format!("Gitee update check failed: {e}")))?;
  let response = client
    .get(GITEE_LATEST_API)
    .header("Accept", "application/json")
    .send()
    .await
    .map_err(|e| network_error(format!("Gitee update check failed: {e}")))?;
  let status = response.status();
  if status.as_u16() == 404 {
    return Err(FetchError::Gitee {
      message: format!("No published release was found at {GITEE_LATEST_API}."),
      kind: Some(KIND_NO_MANIFEST.to_string()),
    });
  }
  if !status.is_success() {
    return Err(network_error(format!(
      "Gitee API returned HTTP {status} while checking for updates."
    )));
  }
  let release: GiteeRelease = response
    .json()
    .await
    .map_err(|e| network_error(format!("Gitee release response was invalid: {e}")))?;
  let manifest_url = release
    .assets
    .iter()
    .find(|asset| asset.name.eq_ignore_ascii_case("latest.json"))
    .map(|asset| asset.browser_download_url.as_str())
    .filter(|url| !url.is_empty());
  let Some(url) = manifest_url else {
    return Err(FetchError::Gitee {
      message: format!(
        "The newest Gitee release carries no latest.json asset ({GITEE_LATEST_API})."
      ),
      kind: Some(KIND_NO_MANIFEST.to_string()),
    });
  };
  tauri::Url::parse(url).map_err(|e| FetchError::Gitee {
    message: format!("Invalid Gitee manifest URL: {e}"),
    kind: Some(KIND_NO_MANIFEST.to_string()),
  })
}

/// Ask the selected update source for an update. GitHub uses the configured
/// release manifest endpoint; Gitee resolves its newest release's latest.json
/// asset and passes that URL to the plugin. The plugin compares versions and
/// returns `None` when current.
async fn fetch_update(
  app: &AppHandle,
  source: UpdateSource,
) -> Result<Option<Update>, FetchError> {
  let builder = app
    .updater_builder()
    .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS));
  let builder = match source {
    UpdateSource::GitHub => builder,
    UpdateSource::Gitee => {
      let manifest_url = gitee_manifest_url().await?;
      builder.endpoints(vec![manifest_url])?
    }
  };
  let updater = builder.build()?;
  updater.check().await.map_err(FetchError::from)
}

/// Translate an updater failure into a message plus an optional kind the UI
/// can localise (docs/design/00021 §3.4).
fn describe_error(
  error: &tauri_plugin_updater::Error,
  endpoint: &str,
) -> (String, Option<String>) {
  use tauri_plugin_updater::Error as UpdaterError;
  match error {
    // The endpoint answered, but with no usable manifest: nothing published
    // yet, or the newest release is a draft / prerelease - `releases/latest`
    // never serves those, so the URL 404s.
    UpdaterError::ReleaseNotFound => (
      format!(
        "No updater manifest was found at {endpoint} - the newest published \
         release must ship a latest.json asset (drafts and prereleases are not \
         served by releases/latest)."
      ),
      Some(KIND_NO_MANIFEST.to_string()),
    ),
    UpdaterError::Network(_) | UpdaterError::Reqwest(_) | UpdaterError::Http(_) => (
      error.to_string(),
      Some(KIND_NETWORK.to_string()),
    ),
    other => (other.to_string(), None),
  }
}

fn describe_fetch_error(error: FetchError, source: UpdateSource) -> (String, Option<String>) {
  match error {
    FetchError::Plugin(e) => describe_error(&e, endpoint_label(source)),
    FetchError::Gitee { message, kind } => (message, kind),
  }
}

/// Run a release check. `force` bypasses the once-per-session guard (manual
/// button); non-forced calls return the cached snapshot when a check already
/// ran this session (the startup path additionally throttles itself to one
/// attempt per local calendar day). Never returns an error: failures land in
/// `snapshot.error`.
///
/// **Single-flight**: while another check (normally the startup one, ~3s after
/// launch) is running this returns the *current* snapshot - `phase:
/// "checking"` with no version yet. That is not an answer: a caller that reads
/// it as "no update" reports the opposite of what the running check is about
/// to find. The UI polls until the phase settles before reporting anything.
pub async fn check(app: &AppHandle, force: bool) -> UpdateSnapshot {
  {
    let state = app.state::<UpdateState>();
    let mut guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
    if guard.in_flight || guard.busy {
      drop(guard);
      return snapshot(app);
    }
    if !force && guard.checked {
      if let Some(cached) = guard.snapshot.clone() {
        drop(guard);
        return cached;
      }
      drop(guard);
      return UpdateSnapshot::new(
        current_version(app),
        PHASE_IDLE,
        install_dir_writable(),
        update_source(app),
      );
    }
    guard.in_flight = true;
    guard.checked = true;
  }

  let source = update_source(app);
  let auto_install = install_dir_writable();
  store(
    app,
    UpdateSnapshot::new(current_version(app), PHASE_CHECKING, auto_install, source),
  );

  let result = fetch_update(app, source).await;

  {
    let state = app.state::<UpdateState>();
    let mut guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
    guard.in_flight = false;
    // A failed or empty check must not leave a stale update behind.
    match &result {
      Ok(Some(update)) => guard.update = Some(update.clone()),
      _ => guard.update = None,
    }
  }

  let current = current_version(app);
  let skipped = settings::get_app_settings(app)
    .map(|s| s.update_skipped_version)
    .unwrap_or_default();

  match result {
    Ok(Some(update)) => {
      let phase = if update.version == skipped {
        PHASE_SKIPPED
      } else {
        PHASE_AVAILABLE
      };
      store(
        app,
        UpdateSnapshot {
          phase: phase.to_string(),
          current_version: current,
          version: Some(update.version.clone()),
          date: update.date.map(|d| d.date().to_string()),
          notes: update.body.clone(),
          release_url: release_page_url(source).to_string(),
          error: None,
          error_kind: None,
          downloaded_bytes: 0,
          total_bytes: None,
          auto_install,
        },
      )
    }
    // No published release yet, or already up to date: nothing to report.
    Ok(None) => store(
      app,
      UpdateSnapshot::new(current, PHASE_IDLE, auto_install, source),
    ),
    Err(e) => {
      let (message, kind) = describe_fetch_error(e, source);
      let mut snapshot = UpdateSnapshot::new(current, PHASE_ERROR, auto_install, source);
      snapshot.error = Some(message);
      snapshot.error_kind = kind;
      store(app, snapshot)
    }
  }
}

/// Hand back the announced update, running a check first when the startup check
/// has not found one (or was skipped).
async fn resolve_update(app: &AppHandle) -> Result<Update, String> {
  {
    let state = app.state::<UpdateState>();
    let guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(update) = guard.update.clone() {
      return Ok(update);
    }
  }
  let snapshot = check(app, true).await;
  if let Some(error) = snapshot.error {
    return Err(error);
  }
  let state = app.state::<UpdateState>();
  let guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
  guard.update.clone().ok_or_else(|| {
    format!("No update available (running {})", snapshot.current_version)
  })
}

/// Download and install the announced update.
///
/// The package is verified against the bundled public key before anything is
/// executed. On Windows the app exits while the installer runs; the plugin
/// passes the NSIS restart flag, so the new version comes back up by itself.
pub async fn update_now(app: AppHandle) -> Result<UpdateSnapshot, String> {
  if !install_dir_writable() {
    return Err(
      "This installation cannot update itself: the executable sits in a protected folder. \
       Download the new version from the release page instead."
        .to_string(),
    );
  }

  {
    let state = app.state::<UpdateState>();
    let mut guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
    if guard.busy {
      drop(guard);
      return Ok(snapshot(&app));
    }
    guard.busy = true;
  }
  // The guard must be released on every exit path, however we leave.
  let guard_app = app.clone();
  let _release = BusyGuard(move || {
    let state = guard_app.state::<UpdateState>();
    let mut guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
    guard.busy = false;
  });

  let update = match resolve_update(&app).await {
    Ok(update) => update,
    Err(e) => {
      let mut snap = snapshot(&app);
      snap.phase = PHASE_ERROR.to_string();
      snap.error = Some(e.clone());
      store(&app, snap);
      return Err(e);
    }
  };

  let mut downloading = snapshot(&app);
  downloading.phase = PHASE_DOWNLOADING.to_string();
  downloading.downloaded_bytes = 0;
  downloading.total_bytes = None;
  downloading.error = None;
  store(&app, downloading);

  let progress = Arc::new(Mutex::new((0u64, None::<u64>, Instant::now())));
  let progress_for_cb = Arc::clone(&progress);
  let progress_app = app.clone();
  let downloaded = update
    .download(
      move |chunk_len, total| {
        let mut state = progress_for_cb.lock().unwrap_or_else(|e| e.into_inner());
        state.0 += chunk_len as u64;
        state.1 = total;
        if state.2.elapsed() < Duration::from_millis(PROGRESS_THROTTLE_MS) {
          return;
        }
        state.2 = Instant::now();
        let (done, total) = (state.0, state.1);
        drop(state);
        let mut snap = snapshot(&progress_app);
        snap.phase = PHASE_DOWNLOADING.to_string();
        snap.downloaded_bytes = done;
        snap.total_bytes = total;
        store(&progress_app, snap);
      },
      || {},
    )
    .await;

  let bytes = match downloaded {
    Ok(bytes) => bytes,
    Err(e) => {
      let mut snap = snapshot(&app);
      snap.phase = PHASE_ERROR.to_string();
      snap.downloaded_bytes = 0;
      snap.total_bytes = None;
      snap.error = Some(e.to_string());
      store(&app, snap);
      return Err(e.to_string());
    }
  };

  let mut installing = snapshot(&app);
  installing.phase = PHASE_INSTALLING.to_string();
  installing.downloaded_bytes = bytes.len() as u64;
  installing.total_bytes = Some(bytes.len() as u64);
  store(&app, installing);

  // Windows: launches the installer and exits the process (the NSIS restart
  // flag brings the new version back). macOS/Linux would need
  // `tauri-plugin-process` + relaunch() - out of scope while targets = nsis.
  update.install(&bytes).map_err(|e| e.to_string())?;
  Ok(snapshot(&app))
}

/// Runs a closure when dropped, so early returns cannot leak the busy flag.
struct BusyGuard<F: FnMut()>(F);

impl<F: FnMut()> Drop for BusyGuard<F> {
  fn drop(&mut self) {
    (self.0)();
  }
}

/// Remember a version the user does not want to be reminded about.
pub fn skip_version(app: &AppHandle, version: String) -> Result<UpdateSnapshot, String> {
  let mut settings = settings::get_app_settings(app)?;
  settings.update_skipped_version = version.clone();
  settings::set_app_settings(app, settings)?;
  let mut snapshot = snapshot(app);
  // Only silence the badge when the skipped version is the one announced.
  if !version.is_empty() && snapshot.version.as_deref() == Some(version.as_str()) {
    snapshot.phase = PHASE_SKIPPED.to_string();
  }
  Ok(store(app, snapshot))
}

/// Clear the skipped version so the next check reports it again.
pub fn clear_skipped_version(app: &AppHandle) -> Result<UpdateSnapshot, String> {
  let mut settings = settings::get_app_settings(app)?;
  settings.update_skipped_version = String::new();
  settings::set_app_settings(app, settings)?;
  let mut snapshot = snapshot(app);
  if snapshot.version.is_some() {
    snapshot.phase = PHASE_AVAILABLE.to_string();
  }
  Ok(store(app, snapshot))
}

/// One-shot notice shown after a completed upgrade.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionNotice {
  /// Version recorded on the previous run.
  pub from: String,
  /// Version now running.
  pub to: String,
}

/// Pending [`VersionNotice`], if the running version differs from the one
/// recorded last session.
pub struct VersionNoticeState(Mutex<Option<VersionNotice>>);

impl Default for VersionNoticeState {
  fn default() -> Self {
    Self(Mutex::new(None))
  }
}

/// Called once from `setup()`: compare the recorded version with the running
/// one, keep a notice when they differ, then persist the running version.
/// Returns `true` when no previous run was recorded (first launch after
/// install) - drives the one-shot missing-OCR-models prompt.
///
/// Pull-based on purpose - an event emitted during `setup()` would race the
/// frontend's listener registration, so the UI asks for the notice instead.
pub fn record_run_version(app: &AppHandle) -> bool {
  let current = current_version(app);
  let mut settings = match settings::get_app_settings(app) {
    Ok(settings) => settings,
    Err(e) => {
      eprintln!("Failed to load settings for the version marker: {e}");
      return false;
    }
  };
  let stored = std::mem::take(&mut settings.last_run_version);
  let first_run = stored.is_empty();
  if stored == current {
    return first_run;
  }
  if !stored.is_empty() {
    let state = app.state::<VersionNoticeState>();
    let mut guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(VersionNotice {
      from: stored,
      to: current.clone(),
    });
  }
  settings.last_run_version = current;
  if let Err(e) = settings::set_app_settings(app, settings) {
    eprintln!("Failed to record the running version: {e}");
  }
  first_run
}

/// Hand the pending "just updated" notice to the frontend (consumed once).
pub fn take_version_notice(app: &AppHandle) -> Option<VersionNotice> {
  let state = app.state::<VersionNoticeState>();
  let mut guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
  guard.take()
}

#[cfg(test)]
mod tests {
  use super::{date_from_unix_utc, path_is_inside};
  use std::path::Path;

  #[test]
  fn formats_utc_calendar_dates() {
    assert_eq!(date_from_unix_utc(0), "1970-01-01");
    assert_eq!(date_from_unix_utc(1_709_164_800), "2024-02-29");
    assert_eq!(date_from_unix_utc(1_767_225_600), "2026-01-01");
  }

  #[test]
  fn recognises_protected_install_locations() {
    // Whole-segment, case-insensitive comparison: `C:\Program FilesX` must not
    // match `C:\Program Files`.
    assert!(path_is_inside(
      Path::new(r"C:\Program Files\DocCraft"),
      r"C:\Program Files"
    ));
    assert!(path_is_inside(
      Path::new(r"c:\program files\DocCraft"),
      r"C:\Program Files"
    ));
    assert!(path_is_inside(
      Path::new(r"C:\Program Files"),
      r"C:\Program Files"
    ));
    assert!(!path_is_inside(
      Path::new(r"C:\Program FilesX\DocCraft"),
      r"C:\Program Files"
    ));
    assert!(!path_is_inside(
      Path::new(r"C:\Users\me\DocCraft"),
      r"C:\Program Files"
    ));
    // An unset environment variable (empty prefix) must never match.
    assert!(!path_is_inside(Path::new(r"C:\anything"), ""));
  }
}
