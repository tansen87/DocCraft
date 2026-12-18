# 超大 PDF（100MB / 3000 页）解析性能优化方案

状态：方案设计，待确认（P0–P2 未开始）
关联：`src-tauri/src/core/{extract_cache,convert,ocr,grid_rebuild,line_draw,paragraph}.rs`、
`src-tauri/src/lib.rs`、`src/components/pdf2md/{pdf-preview,render-pdf-pages,convert-workspace}.tsx`
前置阅读：`docs/design/00024_pdf-memory-release-on-file-switch.md`

---

## 1. 现象

打开并转换一个 100 MB、3000 页的 PDF：

- 1 小时没有结果，界面只有"转换中"，没有进度；
- 单核 CPU 打满（若开着 OCR，多核也打满）；
- 期间点取消/关闭都不生效（`spawn_blocking` 无法中断）。

这不是"某处小 bug"，而是三件事叠加：**同文档解码两遍 + 每页扫一遍全量 item + 没有进度/取消**。
下面按调用链拆开，并给出分级优化方案。

---

## 2. 调用链与成本模型

```
选中文件 → detect_pdf            （仅元数据 + 抽样内容流扫描，秒级）
点"转换"
  └─ extract_cache::extract_fresh(path)
       ├─ fs::read(100MB)                       ① 读盘 100MB（几百 ms）
       ├─ pdf_inspector::extract_pages_markdown_mem(&buf, None)   ② 全量解码 #1
       │    3000 页：解析字体/CMap、反压内容流、逐页表格/分栏启发式
       └─ pdf_inspector::extract_text_with_positions_mem(&buf)    ③ 全量解码 #2
            再次解析全部字体与内容流，只为拿 TextItem
  └─ grid_rebuild::rebuild_pages(pages, items, …)                 ④ O(页数 × item 数)
       每页都 `items.iter().filter(it.page == page_no)` —— 3000 × 30 万 ≈ 9 亿次
  └─ paragraph::apply / rebuild_document_for_pages                  ⑤ 线性
```

`extract_cache.rs:94-113`（②③）、`grid_rebuild.rs:65-96` 与 `:170-215`（④）。

| 阶段 | 复杂度 | 3000 页/100MB 的量级 | 现状 |
|---|---|---|---|
| ① 读文件 | O(size) | ~0.3 s | 正常 |
| ② markdown 全量解码 | O(页数 × 页内容) | **主成本**（分钟~几十分钟） | 每次转换都跑 |
| ③ items 全量解码 | 同上 | **再一遍**（与 ② 同量级） | 每次转换都跑 |
| ④ 逐页重建 | **O(页 × item)** | 9 亿次比较 + 3000 次 Vec 分配 | 每次转换都跑 |
| ⑤ 段落/拼装 | O(文本量) | 亚秒 | 正常 |
| ⑥ OCR（若开启） | O(页数 × 渲染+识别) | 3000 页 × 180 DPI 渲染 + 逐页 IPC + 识别 | **小时级，CPU 打满** |

（表格中的秒数是量级估计；②③ 的真实耗时取决于字体数量、图片多少、是否加密，需用 §6 的计时确认。）

---

## 3. 已确认的问题

### P1. 同一文档解码两遍（最大头）

`extract_fresh` 为了同时拿到"PDF 官方 markdown（表格/标题）"和"带坐标的 item（行重建）"，
调用了两个各自加载并解码整篇文档的 API。100 MB 文档每个都是一次完整解析：
`pdf-inspector` 内部载入全部 PDF 对象、解压内容流、构建字体 CMap。3000 页 → 两倍成本，且内存峰值翻倍。

### P2. 逐页线性扫描全量 item（O(页 × item)）

`rebuild_pages` / `rebuild_pages_filtered` 对每一页都遍历一次全部 `items`：

```rust
let page_items: Vec<&TextItem> = items.iter().filter(|it| it.page == page_no && …).collect();
```

3000 页 × 30 万 item ≈ 9 亿次比较（`trim()` 只对命中项执行，但比较本身免费也只是相对 ② 而言）。
这一段单独不致命，但它是**纯浪费**，且每次带排除/水印的转换还会再跑一遍同样的扫描。
`line_draw::to_text_elements` / `page_image_bboxes` 也是同样的逐页全量扫描模式。

### P3. 没有进度、不能取消

`convert_pdf` 是一次阻塞调用，中途没有任何事件。用户看到的就是"卡住 1 小时"；
而 `spawn_blocking` 里的解码无法中断，点关闭也只是把窗口藏起来（00024 已做的代次机制只保证结果不回写缓存）。

### P4. OCR 路径对 3000 页是灾难

- 前端 `render-pdf-pages.ts:37-73` 把**每一页**按 `OCR_RENDER_SCALE = 2.5`（≈180 DPI）渲染成
  PNG、`toDataURL` 转 base64、逐页 IPC 交给后端；3000 页就是 3000 次渲染 + 3000 次大字符串传输。
- 同时 `PdfPreview` 已经为预览打开了一个 pdf.js 文档，OCR 又 `getDocument` 打开**第二个**，
  100 MB 文档被 pdf.js 解析两次、两个 worker 同时抢 CPU。
- `forceLocal`/`forceAi` 模式不看页面是否已经有文本层，所有页一律渲染 + 识别。

### P5. 缓存对超大文档失效，导致重复付出全部成本

00024 设了 128 MB 保留上限（`extract_cache::EXTRACT_CACHE_BUDGET_BYTES`）。
一个 3000 页文档的 `FullExtraction`（几十万 TextItem + 每页 markdown）通常远超 128 MB，
于是"转换一次不缓存"，改个段落模式/再点一次转换就又要重跑 ②③④。

### P6. 前端 3000 页预览不是虚拟化

`pdf-preview.tsx` 一次性渲染 3000 个页面容器并挂 3000 个 `IntersectionObserver` 目标；
每渲染一页就 `setAspects` 一次，触发整个 `PageGrid` 重建（3000 个元素 + 3000 个回调闭包）。
滚动时持续重排，叠加 ②③ 的 CPU 争用，整体观感就是"打开就很慢"。

### P7. 次要浪费

- `convert.rs:59` 之后 `page_markdowns.clone()`、`ocr.rs` 里同样的 `Vec<String>` 深拷贝；
- `ocr.rs` 里 `ext.pages_with_tables.clone()` 等小 Vec 拷贝；
- `detect_pdf`（打开文件）与转换各自 parse 一次 100 MB 文档。

---

## 4. 优化方案

按"低风险高收益 → 结构性改造"分三级。

### P0 立即可做（不改变输出，先解决"卡死一小时"）

1. **page → item 索引，消除 O(页 × item)**
   在 `FullExtraction` 里增加 `item_ranges: Vec<(u32, u32)>`（按页排序后每页的 `[start, end)`），
   `rebuild_pages` / `rebuild_pages_filtered` / `line_draw` 改为按页切片访问：
   `&items[ranges[page]]`。排序一次 O(N log N)，此后每页 O(该页 item 数)。
   预期：④ 从数十亿次比较降到线性，含排除/水印的重复扫描同样受益。

2. **去掉多余深拷贝**
   `convert.rs` / `ocr.rs` 不再 `page_markdowns.clone()`，改成按页 `Vec<&str>` 或直接 move；
   `pages_with_tables.clone()` 改为借用。预期省几百 MB 临时分配。

3. **阶段计时 + 进度 + 取消**
   - `ConvertResult` 增加 `#[serde(skip_serializing_if = "Option::is_none")] stage_timings: Option<StageTimings>`
     （`read_ms` / `markdown_ms` / `items_ms` / `rebuild_ms` / `paragraph_ms`），仅用于诊断与状态栏提示；
   - 新增事件 `convert://progress`（`{ stage, current, total }`），在 ② 之后、逐页重建的每 N 页、
     段落合并前后各推一次，前端状态栏显示"解析 1240/3000 页"；
   - 取消：`convert_pdf` 接受 `cancel_token: Arc<AtomicBool>`（IPC 侧用 `convert_cancel` 命令置位），
     在逐页重建与段落阶段检查；解码阶段不可中断，但至少能立刻停在 ④/⑤，并在返回后不再占用后续。

4. **大文档建议**
   页数 > 800 且 OCR 模式为 `force*` 时，转换前弹一次确认："该文档 3000 页，全文档 OCR 预计数小时，
   建议改用'图片页'模式或分批转换"。纯文本转换则提示"首次转换较慢，之后已缓存"。

#### P0 实施记录（已完成）

| 改动 | 位置 | 说明 |
|---|---|---|
| page→item 索引 | `core/grid_rebuild.rs`：新增 `pub fn page_ranges`、`page_slice` | `items` 在 `extract_fresh` 里按 `page` 稳定排序一次，`FullExtraction.item_ranges` 随缓存共享；`rebuild_pages` / `rebuild_pages_filtered` / `line_draw` 全部按页切片 |
| 索引随过滤重建 | `rebuild_pages_filtered` | 过滤后对副本重算索引（O(N)），未过滤时直接借用原切片和原索引，不再整篇 `to_vec()` |
| 去深拷贝 | `core/convert.rs`、`core/grid_rebuild.rs` | 无排除/水印时直接借用 `ext.page_markdowns` / `line_meta`，不再 `clone()` 整篇；过滤分支才物化新 `Vec`。`ocr.rs` 仍保留一次克隆（会话需要自身持有 markdown） |
| 阶段计时 | `models::StageTimings`、`extract_cache::extract_fresh` | `read/markdown/items/rebuild/paragraph` 逐段计时 + `cached` 标志，随 `ConvertResult.stageTimings` 返回（混合 OCR 路径暂为 `None`） |
| 进度事件 | `convert://progress` → `{ jobId, stage, current, total }` | 阶段切换必发；逐页重建按 ~100ms 节流；前端状态栏显示"正在解析第 n/总数 页" |
| 软取消 | `ConvertCancel`（`HashSet<jobId>`）+ `convert_cancel(jobId)` | `convert_pdf` 增加 `jobId` 参数，阶段边界检查；取消返回 `null`，前端保留上一次结果并提示"已取消转换"。批量队列的"停止/取消单条"也会调用 `convert_cancel` |
| 大文档确认 | `convert-workspace.tsx`（`LARGE_DOC_PAGES = 800`） | `forceLocal` / `forceAi` 且页数 > 800 时先弹系统确认框 |

已知限制（P0 不改）：

- pdf-inspector 的解码本身不可中断，取消最早在解码返回后的检查点生效；解码期间没有进度（只能在阶段切换时提示）。
- 混合 OCR 路径（`hybrid_session_start`）的抽取阶段仍无进度事件，只有逐页 OCR 进度；其取消仍走 `abortHybridSession`。
- 阶段耗时目前输出到开发者控制台（`console.info("[convert] stage timings")`），未做成 UI 面板。

### P1 结构性提速（已完成）

#### P1 实施记录

| 改动 | 位置 | 说明 |
|---|---|---|
| 单次解码 | `core/extract_cache.rs::extract_fresh`、新增 `core/layout_probe.rs` | 先跑一遍 `extract_text_with_positions_mem` 拿到全量 items（按页稳定排序 + `page_ranges`），文本页直接用 `grid_rebuild::rebuild_document_from_items` 重建；**只有**"表格页 / 乱码页"才把手里的 buffer 再交给 `extract_pages_markdown_mem(&buf, Some(&pages))`（页过滤只解码这些页）。纯文本文档因此只解码一次，markdown 阶段耗时归零 |
| 页面分类探针 | `core/layout_probe.rs` | `table_like_pages`（同一行 ≥3 个对齐单元格，或两列窄单元格）、`multi_column_pages`（多列文本：用于抑制段落跨列合并）、`garbled_pages`（私用区 / U+FFFD / 控制字符 > 30%）。探针宁可多报：多报只是那一页走慢路径，漏报才会改变输出 |
| 空页/图片页 | `grid_rebuild::rebuild_document_from_items` | 无文本层的页按 pdf-inspector 的格式补 `![Image: ImN](image)` 占位并标 `needs_ocr`，与上游 markdown 结果一致，因此不需要为扫描页跑第二遍 |
| 开关 | `AppSettings.singlePassExtraction`（默认 **开**）+ 设置页开关 | 关闭即回到逐字符一致的两遍解析；缓存键包含该开关，切换不会拿到旧模式的提取结果 |
| 缓存预算自适应 | `extract_cache::cache_budget_bytes()` | 可用物理内存 × 25%，夹在 [128 MB, 512 MB]；`last_eviction_reason()` + `extract_cache_eviction_reason` 命令，状态栏在"文档过大未缓存"时给出具体数值 |
| OCR 路径 | `src/lib/pdf-doc-registry.ts`、`render-pdf-pages.ts`、`pdf-preview.tsx` | 预览把已打开的 pdf.js 文档登记到注册表，OCR 渲染优先借用同一份（不再二次解析同一文件；预览被销毁时把 destroy 延后到最后一个借用者）；渲染 2.5 → 2.0（~144 DPI）、PNG → JPEG q=0.9（单页 payload ~2 MB → ~300 KB）；渲染改为 2 页预取流水线，让栅格化与 OCR 推理重叠 |

已知取舍（与 P0 一致的记录方式）：

- 表格页/乱码页仍要第二次 `load_document`（lopdf 解析对象），但这批页之外的页不再参与 markdown 解码；纯文本大文档为 0。
- 多列页的"列"判定改为本地探针（上游只对进入第二遍的页给结论），在 `smart` / `none` 段落模式下若探针漏判，可能出现跨列合并；`guided`（默认）不合并，无影响。
- 单次解码下 `pages_with_columns` 不再来自上游的版面统计，`is_complex` 也由本地探针决定。**发布前建议用 00026 §7 的 5 个真实文档做一次逐字符 A/B。**

### P1 原始方案（对照用）

5. **单次解码：只跑一遍 items，页面 markdown 由 items 派生**
   目前 ②③ 是两次全量 parse。改造为：
   - ③ `extract_text_with_positions_mem` 拿全量 items（一次 parse）；
   - 每页 markdown：
     - 非表格页：沿用现有 `grid_rebuild` 行重建（本来就只用 items，输出不变）；
     - 疑似表格页：用 pdf-inspector 公开的 `to_markdown_from_items_with_rects(page_items, options, &[])`
       生成该页 markdown（同一份 items，不再 parse 文档），或在 P2 阶段对少量表格页单独跑 `extract_pages_markdown_mem(&buf, Some(&[p]))`；
   - `needs_ocr` / `pages_with_columns` 由 items + 现有启发式补上（`merge_ocr_pages` 已覆盖空页）。
   用现有测试夹具 + 5 个真实文档做逐字符 A/B；不一致时按开关回退旧路径（`singlePassExtraction`，默认开、可关）。
   预期：② 整段消失，主成本减半，内存峰值减半。

6. **OCR 路径优化**
   - 复用预览的 pdf.js 文档：`PdfPreview` 暴露 `getDocument()` 的加载任务（或把 `renderPdfPagesForOcr`
     改为接受已有的 `PDFDocumentProxy`），避免同一 100 MB 文件被解析两次；
   - 渲染参数：`OCR_RENDER_SCALE` 2.5 → 2.0（约 144 DPI，PaddleOCR 与主流视觉模型精度几乎不变），
     编码 PNG → JPEG(q=0.9)，单页 payload 从 ~2 MB 降到 ~300 KB；
   - 渲染并发：当前严格"渲染一页 → 识别一页"，改为 2–3 页预渲染流水线（有界队列），
     让 CPU 渲染与 OCR 推理重叠；
   - 只 OCR 需要的页：`force*` 模式保留但受 §4 的确认保护；`nonText*` 模式本就只处理空页。

7. **缓存预算自适应**
   `EXTRACT_CACHE_BUDGET_BYTES` 改为按"可用物理内存 × 25%，上限 512 MB"计算；同时暴露
   `extract_cache::last_eviction_reason()`，状态栏提示"文档过大未缓存，下次转换将重新解析"。

### P2 体验与可扩展性（P2-8 / P2-10 已完成，P2-9 受上游 API 阻塞）

#### P2 实施记录

| 改动 | 位置 | 说明 |
|---|---|---|
| 预览虚拟化 | `src/components/pdf2md/pdf-preview.tsx` | `PageGrid` 只挂当前窗口（视口 ± 1200px 过扫描，最少 6 页），卡片绝对定位在一片"估算总高"的容器里，因此 3000 页也只存在约 20 个 wrapper / canvas / IO 目标。滚动按 `requestAnimationFrame` 节流喂 `scrollTop`，窗口滑动时旧卡片卸载、新卡片挂载 |
| 稳定的 callback ref | 同上 | `onWrapperRef(page)` / `onCanvasRef(page)` 的闭包按页缓存在 `Map` 里。React 在 ref 身份变化时会先以 `null` 调用再以元素调用，若每次渲染产生新闭包，就会在每帧把"已渲染"标记和 IO 订阅全部清掉——这是虚拟化最容易踩的坑。canvas 卸载时才清 `rendered`，否则卡片回到窗口时会是一片空白 |
| IO 订阅随窗口维护 | 同上 | observer 由 ref 回调动态 `observe`/`unobserve`；卸载的卡片不会收到 IO leave 事件，所以在 ref 清理里把它从 `visible` 移除，避免 `visible` 长到整篇文档 |
| 跳页 | 同上 | 目标卡片通常未挂载，先按估算偏移 `scrollTo`（这一步会把它挂进窗口），随后在 rAF 里最多 30 帧等待真实元素出现再校正一次，远距离跳转仍是瞬移 |
| 页级并行 | 新增 `src-tauri/src/core/par.rs`（`map_pages`） | 单次解码后每页都是纯 CPU：`thread::scope` 按页分片、上限 8 线程、≥16 页才分片，结果按页序回填，输出与串行逐字符一致 |
| 版面信号合并为一次遍历 | `core/layout_probe.rs::analyze` | 原来表格/分栏/乱码各扫一遍 items，现在一次分片遍历同时产出 `PageSignal{table, columns, garbled}`，重建与探针都用它 |

已知取舍：

- 卡片高度用估算比例（未知时 0.7071）定位，遇到横竖混排的文档，未渲染页的高度是估算值，滚过之后会按实际比例校正；同一文档内比例差异越大，滚动条位置越"跳"。纯 A4 文档无此现象。
- `renderPageOverlay` 只对已挂载的页生效：排除区域编辑器看不到视口外的覆盖层（本来也看不见）。

#### P2-9（真正的页级流水线）：仍然阻塞

pdf-inspector 1.25.2 / 1.27.2 的公开 API 没有"一次加载、按页取结果"的句柄。每次调用都会重新解析整篇文档，所以"分批调用 + 并发"只会更慢（100 MB × 15 批 × 2 遍）。等上游提供句柄式 API 后，才可以把解码也做成窗口式流式（有界内存、可取消、可并行）。

### P2 原始方案（对照用）

8. **前端虚拟化**：`PageGrid` 改为按估算页高做窗口化（只挂 ~20 个容器），滚动时回收；
   `aspects` 用 `Map` + `useSyncExternalStore` 或按页粒度订阅，避免每次渲染重建 3000 元素。
9. **真正的页级流水线**：若 pdf-inspector 后续暴露"一次加载、按页取结果"的句柄式 API，
   可把 ②③ 改成窗口式流式处理（有界内存、可随时取消、可并行）；目前公开 API 每次调用都会重新
   加载文档，**不要**用"分批调用"换并发——100 MB × 15 批 × 2 遍的重复 parse 会更慢。
10. 页级并行评估：在 §5 单次解码落地后，items 已在内存，行重建/段落是纯 CPU 且无 IO，
   可按页并行（std::thread + 有界任务池）进一步提速 4–8×。

---

## 5. 预期收益

| 措施 | 对 3000 页/100MB 的影响 |
|---|---|
| P0-1 索引 | ④ 从 O(页×item) 降到 O(item)，预计省 10 s–数分钟，并让排除/水印转换不再重复扫全量 |
| P0-2 去拷贝 | 临时内存降数百 MB，减少分配抖动 |
| P0-3 进度/取消 | 不再"静默一小时"；可随时停下 |
| P1-5 单次解码 | 主成本减半（最有效的一步） |
| P1-6 OCR 优化 | 全文档 OCR 从小时级降到分钟级（渲染量、payload、重复 parse 三项） |
| P1-7 缓存自适应 | 大文档改参数/重转不再重新解析 |
| P2-8 虚拟化 | 打开/滚动不再卡；预览 CPU 占用明显下降 |

---

## 6. 实施前先测量（强烈建议第一步）

在 `extract_fresh` 与 `convert_pdf` 内加 `Instant` 打点，把各阶段耗时写进 `stage_timings`
并打印到 stderr / 状态栏 tooltip。拿用户这份 100 MB 文档跑一次，就能确认：

- ② 与 ③ 各占多少（决定 P1-5 的优先级）；
- ④ 是否真的到分钟级（决定 P0-1 的收益）；
- 是否存在 PDF 解析异常慢的单页（例如超大矢量图、扫描页混排）。

预期结论：② + ③ 占 80% 以上，④ 占 5–15%，OCR 模式下 ⑥ 占绝对多数。

---

## 7. 验收标准

1. 100 MB / 3000 页纯文本 PDF：转换有可见进度，可取消；开启单次解码后总耗时相比现状下降 ≥ 40%，
   峰值内存下降 ≥ 30%；
2. 3000 页文档转换期间界面不冻结，预览滚动不掉帧（虚拟化后）；
3. 3000 页 + `forceLocal` OCR：转换前有明确警告；改用"图片页"模式时只渲染真正需要 OCR 的页；
4. 输出与改动前逐字符一致（A/B 用至少 5 个真实文档，覆盖表格页、分栏页、扫描页）；
5. 水印过滤、排除区域、划线表格、Markdown→Excel 全部回归通过；`cargo test`、`pnpm exec tsc --noEmit` 通过。

---

## 8. 风险与取舍

| 风险 | 说明 | 缓解 |
|---|---|---|
| 单次解码改变表格页输出 | pdf-inspector 的表格启发式依赖其内部 items+rects | 只对疑似表格页走 `to_markdown_from_items_*` 或定向 `extract_pages_markdown_mem(&buf, Some(pages))`；提供开关回退 |
| 取消是"软取消" | 解码阶段不可中断 | 至少在解码完成后立即停止后续阶段；结果不写缓存（00024 已有代次机制） |
| 索引失效 | 增删 item 后索引必须重算 | 索引随 `FullExtraction` 一起构建，过滤类操作基于切片副本重新索引或不改索引 |
| OCR 降采样损失精度 | 2.5 → 2.0 | 先做 A/B（同一批扫描页对比识别置信度），必要时保留设置项 |
| 并行渲染内存 | 2–3 页预渲染 | 有界队列 + 页级 canvas 立即释放 |

---

## 9. 实施计划

| 阶段 | 内容 | 预估 |
|---|---|---|
| **P0** | 阶段计时 + 进度/取消；page→item 索引；去深拷贝；大文档 OCR 确认提示 | ★★ 0.5 天 |
| **P1** | 单次解码（A/B 保证一致，带开关）；OCR 复用预览文档 + 降采样 + 流水线；缓存预算自适应 | ★★★ 1–1.5 天 |
| **P2** | 预览虚拟化；页级并行；页级流式（依赖上游 API） | ★★ 1 天 |