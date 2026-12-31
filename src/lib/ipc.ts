import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type {
  AppSettings,
  ConfigImportResult,
  ConvertResult,
  DetectResult,
  DrawTableRequest,
  DrawTableResult,
  ExcludeRegions,
  HybridSessionInfo,
  ImageTableRequest,
  ImageTableResult,
  LayoutModelInfo,
  MdAnalyzeResult,
  MdExportResult,
  ModelProgress,
  ModelsSnapshot,
  LocalImportResult,
  OcrImageResult,
  OcrVendor,
  OcrVendorInput,
  MonitorSnapshot,
  ShotRegion,
  UsageInput,
  UsageStats,
  UpdateSnapshot,
  VersionNotice,
} from "./types";

export const detectPdf = (path: string) =>
  invoke<DetectResult>("detect_pdf", { path });

/**
 * Drop the backend's cached full-document extraction for `path` (or any
 * cached document when omitted), so deleting / closing a PDF releases its
 * memory immediately (docs/design/00024).
 */
export const releasePdfCache = (path?: string) =>
  invoke<void>("release_pdf_cache", { path: path ?? null });

/**
 * Why the last extraction was not cached (00026 P1-7), or `null` when it was.
 * Lets the UI warn that the next conversion will parse the file again.
 */
export const cacheEvictionReason = () =>
  invoke<string | null>("extract_cache_eviction_reason");

/** Convert locally. Resolves to `null` when the job was cancelled (00026). */
export const convertPdf = (
  path: string,
  pageRange?: string,
  exclusions?: ExcludeRegions | null,
  jobId?: string,
) =>
  invoke<ConvertResult | null>("convert_pdf", {
    path,
    pageRange: pageRange ?? null,
    exclusions: exclusions ?? null,
    jobId: jobId ?? null,
  });

/**
 * Ask the backend to stop the conversion started with `jobId`. It stops at its
 * next checkpoint (pdf-inspector's decode itself cannot be interrupted), then
 * `convertPdf` resolves to `null`.
 */
export const convertCancel = (jobId: string) =>
  invoke<void>("convert_cancel", { jobId });

/** Begin a hybrid session: text pages extracted once, kept on the backend. */
export const startHybridSession = (
  path: string,
  ocrPages: number[],
  pageRange?: string,
  exclusions?: ExcludeRegions | null,
) =>
  invoke<HybridSessionInfo>("hybrid_session_start", {
    path,
    ocrPages,
    pageRange: pageRange ?? null,
    exclusions: exclusions ?? null,
  });

/** Stream one rendered page through the OCR provider. */
export const hybridPageOcr = (
  sessionId: string,
  page: number,
  imagePng: string,
) => invoke<string>("hybrid_page_ocr", { sessionId, page, imagePng });

/** Reassemble text + OCR pages in document order. */
export const finishHybridSession = (sessionId: string) =>
  invoke<ConvertResult>("hybrid_session_finish", { sessionId });

/** Abandon a session (cancelled / failed before finishing). */
export const abortHybridSession = (sessionId: string) =>
  invoke<void>("hybrid_session_abort", { sessionId });

export const exportMarkdown = (path: string, content: string) =>
  invoke<void>("export_markdown", { path, content });

/** Convert one standalone image (PNG / JPEG) to Markdown via OCR. */
export const ocrImageToMd = (path: string) =>
  invoke<OcrImageResult>("ocr_image_to_md", { path });

/** Freeze every monitor into a snapshot for region selection. */
export const beginScreenshot = () =>
  invoke<MonitorSnapshot[]>("screenshot_begin");

/** Recognize the selected monitor region (finishes the snip session). */
export const screenshotOcrRegion = (region: ShotRegion) =>
  invoke<OcrImageResult>("screenshot_ocr", { region });

/** Cancel an in-progress snip session (restores cached state + main window). */
export const cancelScreenshot = () => invoke<void>("screenshot_cancel");

/** Disable the OS show/hide window transition for the calling window. */
export const disableWindowAnimations = () =>
  invoke<void>("disable_window_animations");

export const getOcrConfig = () => invoke<OcrVendor[]>("get_ocr_config");

export const saveOcrConfig = (vendors: OcrVendorInput[]) =>
  invoke<void>("save_ocr_config", { vendors });

export const revealOcrKey = (vendorId: string) =>
  invoke<string | null>("reveal_ocr_key", { vendorId });

export const getAppSettings = () => invoke<AppSettings>("get_app_settings");

export const setAppSettings = (settings: AppSettings) =>
  invoke<void>("set_app_settings", { settings });

/** List the layout models discovered under `resources/models/layout/`. */
export const listLayoutModels = () =>
  invoke<LayoutModelInfo[]>("list_layout_models");

/** Append one usage event to the local JSONL stats log (never uploaded). */
export const recordUsage = (entry: UsageInput) =>
  invoke<void>("record_usage", { entry });

/** Aggregate the local usage log into today / month / total counters. */
export const getUsageStats = (today: string) =>
  invoke<UsageStats>("get_usage_stats", { today });

/** Delete the local usage log ("clear statistics" in settings). */
export const clearUsageStats = () => invoke<void>("clear_usage_stats");

/** Export app settings + OCR vendors to a JSON file. When `includeSecrets`
 * is set, API keys are written in plaintext (the caller must warn first). */
export const exportConfig = (path: string, includeSecrets: boolean) =>
  invoke<number>("export_config", { path, includeSecrets });

/** Import a configuration file: vendors merge by id, settings are applied. */
export const importConfig = (path: string) =>
  invoke<ConfigImportResult>("import_config", { path });

/** Trigger a release check and return the resulting snapshot. `force` skips
 *  the once-per-session guard (the manual header button passes true). The
 *  automatic startup check itself runs at most once per local calendar day. */
export const checkForUpdate = (force = true) =>
  invoke<UpdateSnapshot>("check_for_update", { force });

/** Current update snapshot (first frame, before events arrive). */
export const getUpdateState = () => invoke<UpdateSnapshot>("get_update_state");

/** Download the announced update, verify its signature and install it.
 *  On Windows the app exits while the installer runs (the call does not
 *  return); errors (download / verification / protected install dir) do. */
export const updateNow = () => invoke<UpdateSnapshot>("update_now");

/** Stop reminding about one version until something newer is published. */
export const skipUpdateVersion = (version: string) =>
  invoke<UpdateSnapshot>("skip_update_version", { version });

/** Clear the skipped version so it shows up again. */
export const clearSkippedVersion = () =>
  invoke<UpdateSnapshot>("clear_skipped_version");

/** Consume the pending "you just updated" notice, if any (one shot). */
export const takeVersionNotice = () =>
  invoke<VersionNotice | null>("take_version_notice");

/**
 * One-shot first-launch prompt: true when this is the first launch after
 * install and the PP-OCR tier used by the local engine is not installed.
 */
export const takeFirstRunOcrPrompt = () =>
  invoke<boolean>("take_first_run_ocr_prompt");

/** Subscribe to update snapshots pushed by the backend. */
export const onUpdateState = (cb: (snapshot: UpdateSnapshot) => void) =>
  listen<UpdateSnapshot>("update://state", (event) => cb(event.payload));

/** Available model groups and whether their files are on disk. */
export const listModels = () => invoke<ModelsSnapshot>("list_models");

/** Download one model group (verified by size + SHA-256 before it is kept). */
export const downloadModels = (group: string) =>
  invoke<ModelsSnapshot>("download_models", { group });

/** Import model files the user dropped in or picked. */
export const addLocalModels = (paths: string[]) =>
  invoke<LocalImportResult>("add_local_models", { paths });

/** Subscribe to model download progress. */
export const onModelProgress = (cb: (progress: ModelProgress) => void) =>
  listen<ModelProgress>("models://progress", (event) => cb(event.payload));

/** Analyze the tables contained in a Markdown file. */
export const analyzeMarkdown = (path: string) =>
  invoke<MdAnalyzeResult>("analyze_markdown", { path });

/** Export all tables of a Markdown file into an xlsx workbook. */
export const exportMarkdownTables = (mdPath: string, xlsxPath: string) =>
  invoke<MdExportResult>("export_markdown_tables", { mdPath, xlsxPath });

/** Extract tables from a PDF based on user-drawn lines. */
export const extractDrawTable = (path: string, drawData: DrawTableRequest) =>
  invoke<DrawTableResult>("extract_draw_table", { path, drawData });

/** Extract tables from user-drawn lines and merge into existing Markdown. */
export const extractDrawTableToMarkdown = (
  path: string,
  drawData: DrawTableRequest,
  existingMarkdown?: string,
) =>
  invoke<string>("extract_draw_table_to_markdown", {
    path,
    drawData,
    existingMarkdown: existingMarkdown ?? null,
  });

/** Extract a table from an image using OCR + drawn vertical lines. */
export const ocrImageTable = (request: ImageTableRequest) =>
  invoke<ImageTableResult>("ocr_image_table", { request });

/** Reveal an exported file in the system file manager (single file: select
 * it; multiple files / failure fallback: open the containing folder). */
export async function revealExport(paths: string | string[]): Promise<void> {
  const list = Array.isArray(paths) ? paths : [paths];
  const { revealItemInDir, openPath } =
    await import("@tauri-apps/plugin-opener");
  const dirOf = (p: string) => p.replace(/[/\\][^/\\]+$/, "");
  if (list.length === 1) {
    try {
      await revealItemInDir(list[0]);
      return;
    } catch {
      /* fall back to opening the folder */
    }
  }
  await openPath(dirOf(list[0]));
}
