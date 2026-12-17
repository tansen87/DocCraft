# Gitee 更新源与 Gitee 发布方案

状态：**已实施**（2026-12-17）
关联：`src-tauri/src/core/update.rs`、`src-tauri/src/models.rs`、`src-tauri/src/lib.rs`、
`src/views/settings.tsx`、`src/lib/types.ts`、`src/i18n/translations.ts`、
`script/publish-gitee-release.mjs`、`.github/workflows/release.yml`

---

## 1. 需求

- 设置页增加"更新源"选项：`GitHub`（默认）/ `Gitee`；
- Gitee 仓库：`https://gitee.com/tansen87/DocCraft`；
- 更新链路与 GitHub 一致：检查更新 → 提示绿点/对话框 → 下载（进度）→ minisign 验签 → 静默安装 → 自动重启；
- 发布链路同时把签名产物发布到 Gitee；Gitee 访问令牌只通过 CI Secret / 环境变量提供，**不写入仓库**。

---

## 2. 方案

### 2.1 为什么不能直接换 endpoint

Gitee Release 没有 GitHub 的 `releases/latest/download/latest.json` 静态别名，清单地址带 tag。
因此 Gitee 源分两步：

1. `GET https://gitee.com/api/v5/repos/tansen87/DocCraft/releases/latest`（公开只读）→
   取 `assets[]` 中名为 `latest.json` 的附件 URL；
2. 把这个清单 URL 交给 `tauri-plugin-updater`（`UpdaterBuilder::endpoints(vec![url])`），
   后续版本比较、清单解析、下载、minisign 验签、安装完全复用现有插件流程。

失败映射：404 / 无 `latest.json` 附件 → `errorKind = "noManifest"`（前端本地化提示）；
网络/HTTP 错误 → `errorKind = "network"`。

### 2.2 配置与状态

- `AppSettings.updateSource: UpdateSource`（`"github"` 默认 / `"gitee"`，未知值回落 GitHub），
  持久化在 `app-settings.json`，随配置导出/导入。
- `UpdateSnapshot.release_url` 按当前更新源返回对应发布页
  （`github.com/.../releases/latest` 或 `gitee.com/tansen87/DocCraft/releases/latest`），
  顶栏"手动下载/发布页"链接自动跟随。
- 保存设置时若更新源发生变化：`update::reset_for_source()` 清空旧检查结果并后台用新源重新检查。
- 启动自动检查（`autoCheckUpdate`）与手动检查均读取当前更新源。

### 2.3 前端

设置页"检查更新"卡片新增"更新源"下拉框（GitHub / Gitee），纳入未保存提示与搜索索引；
更新对话框/无清单提示文案改为不绑定具体平台（"发布页"）。

### 2.4 Gitee 发布链路

`script/publish-gitee-release.mjs`（tag push 时由 `.github/workflows/release.yml` 在
tauri-action 之后调用，`GITEE_TOKEN` 来自 GitHub Actions Secret，未配置时跳过）。
tag push 现在直接发布 GitHub Release（`releaseDraft: false`），不再需要手动点 Publish；
若手动发布/补发 GitHub Release，`.github/workflows/sync-gitee-release.yml` 会在
`release: published` 事件（或 `workflow_dispatch` 指定 tag）下从 GitHub Release 下载
安装包与签名并同步到 Gitee（脚本 `FETCH_FROM_GITHUB=1` 模式，同样幂等）。

1. 读取构建产物 `DocCraft_<version>_x64-setup.exe` + `.exe.sig`；
2. 生成 Gitee 指向的 `latest.json`（`version` / `notes` / `pub_date` /
   `platforms["windows-x86_64" & "windows-x86_64-nsis"].{signature,url}`，
   `url` = `https://gitee.com/tansen87/DocCraft/releases/download/<tag>/<exe>`）；
3. Gitee API：`GET /releases/tags/<tag>`（返回 `null` 视为不存在）→ 不存在则
   `POST /releases` 创建 → `POST /releases/<id>/attach_files` 上传
   exe、sig、latest.json（同名已存在则跳过，可重跑）；
4. token 仅以 `access_token` 参数/表单字段在内存中使用，不落盘、不写日志。

---

## 3. 已完成的发布

已把 `v0.3.5`、`v0.3.6` 的 GitHub 正式产物（安装包、签名、更新日志）发布为 Gitee Release，
上传了安装包、`.exe.sig` 与指向 Gitee 的 `latest.json`，并验证 Gitee API `releases/latest`、
`latest.json` 与安装包下载地址可正常访问。

> 注意：GitHub-hosted runner 访问 Gitee Release API 正常（创建 release 成功），但上传
> 7MB 附件 `attach_files` 会在 2–5 分钟后超时（同一脚本在本机网络几秒完成）。因此 CI 中的
> Gitee 步骤标记为 `continue-on-error`，若未能自动上传，可在发布后于本机执行：
> `FETCH_FROM_GITHUB=1 TAG=vX.Y.Z GITEE_TOKEN=<token> node script/publish-gitee-release.mjs`
> （或用 `BUNDLE_DIR=<构建产物目录> TAG=... VERSION=...` 走本地构建产物模式）。

---

## 4. 验收

- 设置页可切换更新源，保存后立即以新源重新检查；
- 选择 Gitee 且当前版本为 0.3.5 时检查更新返回"已是最新"；
- 选择 Gitee 且新版本发布（含 latest.json）时可提示更新、下载并通过 minisign 验签安装；
- 选择 GitHub 行为与改动前一致（默认源）；
- 仓库内不出现任何 Gitee 令牌；`cargo test`、`pnpm exec tsc --noEmit` 通过。