# 删除 / 切换 PDF 时的内存占用与释放优化方案

状态：**已实施**（P0 / P1 已完成，P2 未开始）
关联：`src-tauri/src/core/extract_cache.rs`、`src-tauri/src/core/convert.rs`、
`src-tauri/src/core/ocr.rs`、`src-tauri/src/core/line_draw.rs`、`src-tauri/src/lib.rs`、
`src/components/pdf2md/pdf-preview.tsx`、`src/components/pdf2md/convert-workspace.tsx`、
`src/views/pdf-to-md.tsx`、`src/lib/ipc.ts`
前置阅读：`docs/design/00001_snip-performance.md`、`docs/design/00010_pdf-exclude-region.md`

---

## 1. 现象

在批量列表 / 单文件工作区里**删除当前 PDF，再添加或切换到另一个 PDF** 时：

1. 解析第一个 PDF 时内存明显上涨；
2. 删除它之后内存不回落（不添加新文件也一直占着）；
3. 再添加新 PDF 解析时内存进一步飙高（旧文件 + 新文件同时占着），多文件顺序处理时更明显。

（另外：启用托盘时点窗口"X"只是 `hide()`，不会退出进程，也会让上述缓存继续驻留——
见 §5.6，作为补充处理。）

---

## 2. 根因分析

### 2.1 删除文件是纯前端操作，后端文档缓存从未被通知释放（直接原因）

- 批量列表的删除 `removeItem`（`pdf-to-md.tsx:245-252`）只做 `mutate(filter)`、
  清队列和 `setActiveItem(null)`，**没有任何后端调用**；
- 后端 `extract_cache` 是进程级静态单槽（`extract_cache.rs:43-49`）：
  `CacheEntry { path, separator, extraction: FullExtraction }`，缓存的是整份文档的
  `items: Vec<TextItem>` + 每页 `page_markdowns` + `line_meta`。删除文件、返回列表、
  甚至关闭预览，都不会清它——直到解析**另一个**文件成功才被替换；
- 所以删除大文件后，内存仍被那份 `FullExtraction` 占着（几十到几百 MB），
  这就是"删了还在占"。

### 2.2 切换/添加新文件时，旧缓存要等新文档解析完才释放（峰值叠加）

`cached_extraction`（`extract_cache.rs:59-82`）：

```rust
let mut guard = CACHE.lock()...;
if let Some(entry) = guard.as_ref() {
  if entry.path == path && entry.separator == separator {
    return Ok(entry.extraction.clone());      // 命中：深拷贝整份文档
  }
}
let extraction = extract_fresh(path, separator)?;   // ← 解析新文档期间，guard 仍持有旧 entry
*guard = Some(CacheEntry { ..., extraction: extraction.clone() }); // 旧 entry 到这一行才被替换
Ok(extraction)                                       // 又返回一份
```

- 请求新文件时，查找不命中但**没有先丢弃旧 entry**，而是持着 `guard` 锁跑完
  `extract_fresh`（整篇全量解码，几秒到几十秒）；
- 期间内存里同时存在：旧文档缓存 + 新文档全量解码结果（`pages`、`items`、
  `page_texts`、`page_markdowns`）+ 写入缓存的 `clone()`；
- 替换完成后才 drop 旧的——峰值 ≈ 2 份完整文档 + 克隆；
- 额外副作用：`guard` 在整个解析期间不释放，批量并发 > 1 时其他文件的解析全部被这把锁串行化。

### 2.3 缓存深拷贝把峰值再放大

- 命中缓存时 `entry.extraction.clone()`（`:71`）深拷贝 `Vec<TextItem>`（每个 `TextItem`
  约 200 B 结构体 + 3 个 `String` 堆分配）和全部字符串；
- 首次写入时 `extraction.clone()` 再复制一份（`:79`）；
- `detect_pdf` 拿到整份克隆只为算 `pages_needing_ocr`（`convert.rs:16-28`），随后丢弃；
- `convert_pdf`（`convert.rs:66`）、`start_session`（`ocr.rs:816`）又各克隆一份；
  `peek_items` 克隆全部 `items`（`extract_cache.rs:86-92`，被 `line_draw.rs:1017-1024` 调用）；
- `extract_fresh`（`:94-113`）里 `pages`、`items`、`page_texts`、`page_markdowns` 同时存活，
  末尾再 clone 一次。

### 2.4 选中/检测文件就触发全量解析并常驻缓存

- 单文件工作区选中文件即调用 `detect_pdf`（`convert-workspace.tsx:332-353`）；
- 批量列表任务启动时 `runJob` 也先 `detectPdf`（`pdf-to-md.tsx:116`）再转换；
- 后端 `convert::detect_pdf` 为了把"提取为空但检测器漏标的图片页"算进
  `pages_needing_ocr`，直接调用 `cached_extraction`，于是"检测"阶段就做了：
  `pdf_inspector::detect_pdf`（加载 1 次）+ `extract_pages_markdown`（加载 2 次）
  + `extract_text_with_positions`（加载 3 次），并把全量结果存入静态缓存。
- 批量列表按顺序处理多个大文件时，每份文档的解析结果都经历一次"旧 + 新 + 克隆"峰值。

### 2.5 前端 PDF 预览卸载时未彻底释放

`pdf-preview.tsx`：

- 切换 `path` 时 cleanup 只做了 `cancelled = true; docRef.current = null; task.destroy()`
  （`:189-217`）；
- 没有对在途 `page.render(...)` 调用 `RenderTask.cancel()`，也没有在卸载时把
  `canvasRefs` 里的 canvas 尺寸清零（清零逻辑只在 resize 和离屏页 `:163-187 / :339-347` 有）；
- 删除当前项 / 从工作区返回列表时组件卸载，canvas 位图（每页按高度渲染，
  MAX_DPR 1.5）与 pdf.js worker/文档内存只能等 GC，往往长时间不回落；
- `BatchItem.result`（整篇 Markdown）随 item 删除才 GC，本身是必需的，不是主因。

### 2.6 （补充）关闭窗口到托盘仍驻留

`lib.rs:715-735`：托盘启用（默认）时 `CloseRequested` → `prevent_close()` + `w.hide()`，
进程不退，上述缓存、OCR 模型缓存（`OcrEngineCache` / `SnipEngineCache` /
`LayoutEngineCache`，`ocr.rs:359-450`）、WebView 里的 pdf.js 文档都还在。
即使修好删除/切换，点"X"后仍会看到内存驻留，建议一并处理（§5.6）。

---

## 3. 目标与非目标

**目标**

1. 删除当前 PDF 时立即释放该文档在后端的解析缓存与前端预览资源，内存回落；
2. 添加 / 切换到另一个 PDF 解析时，**先释放旧文档再解析新文档**，峰值只与单个文档相关，
   不随历史文件数增长；
3. 消除缓存深拷贝造成的 2–3 倍放大；
4. 仅检测/打开文件不再全量解析并常驻缓存（检测本身 10–50ms、低内存）；
5. 不改变转换结果（回归基线逐字符一致）；不新增默认开启的行为变化。

**非目标**

- 不修改 pdf-inspector 内部算法；不引入新依赖；
- 不做页级流式转换（超长文档整篇解码仍需要，列为 P2 评估）；
- 不取消 OCR 模型的正常常驻复用（删除文件不必清模型缓存，见 §5.6 仅隐藏时清）。

---

## 4. 总体方案

```
删除当前 PDF（批量列表 removeItem / 返回列表）
  前端 → invoke("release_pdf_cache", { path })
        → extract_cache::release(Some(path))  // 匹配则清空、drop Arc
  前端 → activeItem = null → ConvertWorkspace / PdfPreview 卸载
        → cancel render + canvas 清零 + loadingTask.destroy()

添加 / 切换 PDF（选中新文件或批量开始）
  detect_pdf：仅 pdf_inspector::detect_pdf（detect_only，不解析文本）
  convert_pdf / start_session：
        cached_extraction(new)
          ├─ 命中同文件：Arc::clone（零拷贝）
          └─ 未命中：先 take 旧 entry 并 drop（释放旧文档）
                      → 再 extract_fresh 新文档 → 存入 Arc（不 clone）
          （clear() 代次递增，解析期间若发生删除/清空则不回写）

窗口关闭（托盘启用，补充）
  CloseRequested → release_working_memory（extract cache + OCR/layout 缓存 + 截帧）
                  → emit "app://suspend"（前端清理 pdf.js）
                  → hide
```

---

## 5. 详细设计

### 5.1 `extract_cache.rs`：Arc 化 + 先释放旧缓存 + 显式 release

```rust
struct CacheEntry {
  path: String,
  separator: String,
  extraction: Arc<FullExtraction>,
}

static CACHE: Mutex<Option<CacheEntry>> = Mutex::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// 清空缓存（所有文件），并使在途解析的结果不回写。
pub fn clear() {
  GENERATION.fetch_add(1, Ordering::SeqCst);
  // 取走旧 entry 后在锁外 drop，避免大对象析构占用锁
  let old = CACHE.lock().unwrap_or_else(|e| e.into_inner()).take();
  drop(old);
}

/// 仅当缓存持有 `path`（或 path 为 None）时清空。删除文件时调用。
pub fn release(path: Option<&str>) {
  let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
  let matched = match (guard.as_ref(), path) {
    (Some(entry), Some(p)) => entry.path == p,
    (_, None) => true,
    _ => false,
  };
  if matched {
    let old = guard.take();
    drop(guard);
    drop(old);
  }
}

pub fn cached_extraction(
  path: &str,
  use_cache: bool,
  separator: &str,
) -> Result<Arc<FullExtraction>, PdfError> {
  if !use_cache {
    return extract_fresh(path, separator).map(Arc::new);
  }
  let generation = GENERATION.load(Ordering::SeqCst);

  // 1) 命中：返回共享引用，零拷贝
  {
    let guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.as_ref() {
      if entry.path == path && entry.separator == separator {
        return Ok(Arc::clone(&entry.extraction));
      }
    }
  }

  // 2) 未命中：先把旧文档取走并在锁外释放 —— 关键：不让旧文档活到新文档解析完
  let old = CACHE.lock().unwrap_or_else(|e| e.into_inner()).take();
  drop(old);

  // 3) 锁外解析新文档（不再持锁，批量并发不再被串行化）
  let extraction = Arc::new(extract_fresh(path, separator)?);

  // 4) 代次未变才写入（调用期间若发生 release/clear 则只返回不缓存）
  if GENERATION.load(Ordering::SeqCst) == generation {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if GENERATION.load(Ordering::SeqCst) == generation {
      *guard = Some(CacheEntry {
        path: path.to_string(),
        separator: separator.to_string(),
        extraction: Arc::clone(&extraction),
      });
    }
  }
  Ok(extraction)
}

/// 返回共享引用，不再克隆整个 items（line_draw 等只借用）。
pub fn peek_extraction(path: &str) -> Option<Arc<FullExtraction>>;
```

要点：

- **返回 `Arc<FullExtraction>`**：`cached_extraction` 命中/未命中都不再深拷贝；
  `convert.rs`、`ocr.rs::start_session` 里 `&ext.page_markdowns` / `ext.items.iter()`
  自动解引用，基本不用改业务代码；
- **未命中先丢旧 entry**：删除当前文件后添加新文件、或直接从 A 切到 B 时，
  旧文档在解析新文档**之前**就被 drop，峰值从"旧 + 新 + 克隆"降为"新一份"；
- **不持锁解析**：修复批量并发时的无谓串行，也避免锁内析构大对象；
- **代次机制**：删除/清空发生在某次解析途中时，该次结果仍返回给调用方用于完成当前请求，
  但不会写回缓存；
- `extract_fresh` 内部：
  - 一次 `std::fs::read(path)` 后分别传 `&buf` 给 `extract_pages_markdown_mem(&buf, None)`
    和 `extract_text_with_positions_mem(&buf)`，避免两份整文件缓冲同时存在；
  - `rebuild_pages` 返回的 `Vec<PageText>` 直接消费（`into_iter()`）得到 `markdown` /
    `line_meta`，去掉 clone。

### 5.2 新增 IPC：`release_pdf_cache`

`lib.rs` 新增命令（同步、轻量）：

```rust
#[tauri::command]
fn release_pdf_cache(path: Option<String>) {
  core::extract_cache::release(path.as_deref());
}
```

`src/lib/ipc.ts` 增加封装 `releasePdfCache(path?: string): Promise<void>`。

前端调用时机：

| 位置 | 调用 |
|---|---|
| `pdf-to-md.tsx::removeItem(id)`（`:245-252`） | 先从 `itemsRef` 里找到该 item 的 `path`，`void releasePdfCache(path)`；同时沿用现有 `setActiveItem(null)` 卸载工作区 |
| 批量列表"清空全部 / 拖入新文件替换"（若有） | `void releasePdfCache()` |
| `ConvertWorkspace` 卸载 / `filePath` 变化 | cleanup 中 `void releasePdfCache(prevPath)`（覆盖单文件工作区"换一个 PDF"与返回列表） |
| 批量 `runJob` 取消 / 删除正在转换的项 | 取消后若该项已不再存在，删除路径同样调用（已有 `removeItem` 覆盖；在途任务由 §5.1 代次保证不回写） |

说明：删除正在转换的项时 `spawn_blocking` 内的 pdf-inspector 解码无法中断，
但其结果返回后会因代次失效被 drop，不会驻留缓存。

### 5.3 首次检测不再全量解析（`convert.rs::detect_pdf`）

```rust
pub fn detect_pdf(path: &str) -> Result<DetectResult, PdfError> {
  let det = pdf_inspector::detect_pdf(path)?;   // detect_only：元数据/字体/页对象
  Ok(DetectResult::from(&det))                  // 不再调用 cached_extraction
}
```

- 选中文件 / 批量开始前的 `detect_pdf` 只返回类型、页数、检测器标记的需 OCR 页、layout，
  不再触发全量文本解析与缓存；
- "空提取页补判需要 OCR" 仍由转换入口完成：`convert_pdf` 的 `merge_ocr_pages`
  （`convert.rs`）和 `start_session` 的空页补判（`ocr.rs`）都基于真实提取结果，
  实际转换与 OCR 行为不变；仅"检测后未转换"时状态栏的 OCR 页列表以检测器为准
  （极少数漏标空页会在转换时正确处理）。
- 代价：detect → convert 不再共享一次解码，首次转换多解码一次；换来添加文件时内存不涨。
  批量路径 `runJob` 里 detect 紧随 convert，同样受益。

### 5.4 前端预览彻底释放（`pdf-preview.tsx`）

- 保存 `loadingTaskRef`（`pdfjs.getDocument(...)` 的返回值）与在途 `renderTasksRef`
  （`Map<number, RenderTask>`）；
- `renderPage` 中 `const task = page.render({ canvas, viewport }); renderTasksRef.current.set(pageNum, task); await task.promise;`
  catch 里区分 `RenderingCancelledException`（不标记为已渲染）；
- 新增统一 `disposeDocument()`：
  1. 对 `renderTasksRef` 每个 task 调 `task.cancel()` 并清空；
  2. 遍历 `canvasRefs` 把所有 canvas 的 `width = height = 0`；
  3. `loadingTaskRef.current?.destroy()`（会一起销毁 `PDFDocumentProxy` 与 worker 侧文档）；
  4. 清空 `docRef` / `renderedRef` / `visible` / `aspects`；
- 在 `path` 变化的 effect cleanup、组件卸载（新增 `useEffect(() => () => disposeDocument(), [])`）
  都调用它；隐藏到托盘时也调用（§5.6）；
- 删除当前项 → `activeItem` 变 `null` → 工作区卸载 → 预览立刻释放 canvas 与 worker 内存。

### 5.5 缓存预算（P1）

- `FullExtraction::approx_bytes()`：`items` 按 `size_of::<TextItem>()`
  + `text/font/font_tag` 容量估算；`page_markdowns` / `line_meta` 按字符串长度与
  `size_of::<LineMeta>()`；加少量容器开销；
- 常量 `EXTRACT_CACHE_BUDGET_BYTES = 128 * 1024 * 1024`（不做成设置项，避免增加界面复杂度）：
  - 超过预算的文档：`cached_extraction` 仍完成本次转换所需数据（返回 `Arc`），
    但**不写入**单槽缓存，用完随最后一个引用 drop；下次操作需要重新解析；
  - 未超预算：保持单槽缓存，供同一文件的重复检测/划线/改参数重转复用。
- 效果：超大 PDF 转换完成后内存回到基线，即使不删除文件也不会长期占用。

### 5.6 补充：关闭窗口到托盘时释放（原 00024 内容保留为优化项）

- 新增 `core/memory.rs::release_working_memory(&AppHandle)`：清 `extract_cache`、
  `OcrEngineCache` / `SnipEngineCache` / `LayoutEngineCache`、`SnipStore` 帧缓存，
  Windows 可选 `SetProcessWorkingSetSize(-1, -1)` trim（需给 `windows-sys` 增加
  `Win32_System_Threading` / `Win32_System_ProcessStatus` features）；
- `lib.rs` `CloseRequested` 且托盘启用时：先 `release_working_memory`、向前端 emit
  `app://suspend`（`PdfPreview` 调用 §5.4 的 `disposeDocument`），再 `w.hide()`；
  托盘 "open" / 窗口重新获得焦点时 emit `app://resume` → 预览重新 `getDocument` 并恢复滚动位置；
- 托盘截图热键只依赖快捷键与 `SnipStore`，不依赖上述缓存，清空后仍正常工作（首次截图重新加载引擎）。

### 5.7 可选（P2）

- 状态栏/设置显示缓存占用估算（`extract_cache::approx_bytes()`），提供"释放内存"按钮；
- 超长文档页级流式转换评估（按页批处理解码，避免整篇 `items` 常驻）。

---

## 6. 修改清单

| 文件 | 改动 |
|---|---|
| `src-tauri/src/core/extract_cache.rs` | `CACHE` 存 `Arc<FullExtraction>`；`release(path)` / `clear()` + `GENERATION`；未命中先 drop 旧 entry；锁外解析；无克隆；`peek_extraction`；`extract_fresh` 单次读文件 + 移动代替 clone；`approx_bytes` + 预算（P1） |
| `src-tauri/src/core/convert.rs` | `detect_pdf` 改为仅 `pdf_inspector::detect_pdf`；`convert_pdf` 适配 `Arc` |
| `src-tauri/src/core/ocr.rs` | `start_session` 适配 `Arc` |
| `src-tauri/src/core/line_draw.rs` | 改用 `peek_extraction` / `Arc` 借用，不再克隆 `items` |
| `src-tauri/src/lib.rs` | 新增 `release_pdf_cache` 命令并注册；`CloseRequested` 释放 + suspend/resume（P1） |
| `src-tauri/src/core/memory.rs`（P1，新增） | `release_working_memory` + Windows trim |
| `src-tauri/Cargo.toml` |（P1）`windows-sys` 增加 Threading / ProcessStatus features |
| `src/lib/ipc.ts` | 新增 `releasePdfCache(path?)` |
| `src/views/pdf-to-md.tsx` | `removeItem` 调 `releasePdfCache(path)`；清空列表时 `releasePdfCache()` |
| `src/components/pdf2md/convert-workspace.tsx` | 卸载 / `filePath` 变化 cleanup 调 `releasePdfCache(prevPath)` |
| `src/components/pdf2md/pdf-preview.tsx` | `loadingTaskRef` / `renderTasksRef`；`disposeDocument()`（cancel render、canvas 清零、`loadingTask.destroy()`）；卸载与 path 变化调用 |
| `docs/index.md` | 补充该 IPC 与行为说明 |

---

## 7. 验收标准

1. **删除即释放**：打开/转换一个 500 页 PDF 后，在列表中删除它（不添加新文件）：
   后端解析缓存被清除，进程内存（私有字节/工作集）明显回落，不依赖解析下一个文件或退出。
2. **切换不叠加**：删除 A 后添加 B 并解析，解析 B 的过程中不再同时持有 A 的
   `FullExtraction`；峰值 ≈ 单份 B 文档（对比修改前：A 缓存 + B 原始 + B 克隆）。
3. **批量顺序处理**：一次批量处理 3 个大 PDF，峰值不随已处理文件数线性增长；
   每完成一个文件后旧文档缓存已释放（除非它在预算内且是当前最后文件）。
4. **打开即轻量**：仅选中文件（不转换）只做检测，无全量解析、无大量内存上涨；
   状态栏类型/页数/检测器标记的 OCR 页正常。
5. **预览释放**：切换/删除 PDF 后 pdf.js 文档与 canvas 内存释放；不出现黑屏/残留旧页。
6. **在途任务**：解析途中删除该文件，解析返回后结果不写入缓存、内存回落；
   再添加同路径或其他文件可正常解析。
7. **超预算**：超过 128 MB 的文档转换后不常驻缓存，内存回到基线，再次操作可正常重解析。
8. **回归**：普通转换、排除区域、水印过滤、划线表格、OCR hybrid、段落模式输出逐字符一致；
   `cargo test`、`pnpm exec tsc --noEmit` 通过。

---

## 8. 风险与取舍

| 风险 | 说明 | 缓解 |
|---|---|---|
| 删除后同文件再次操作需要重解析 | 缓存已按设计清空 | 删除是显式操作，重解析成本可接受；保留在列表中的文件切换由缓存复用（同文件命中） |
| detect 不再预热缓存 | 首次转换多一次解码 | 打开/添加时低内存；转换后按预算缓存 |
| 在途解析不可中断 | 删除正在转换项时后台仍跑完 | 代次失效丢弃结果不回写；前端取消 token 忽略迟到结果 |
| 状态栏 OCR 页列表略变 | 检测器漏标的空图片页要转换时才补入 | 转换入口已有补判，实际转换结果不变 |
| 并发转换 | 旧实现持锁解析导致串行；改锁外解析后并发真正并行 | 内存峰值 = 并发数 × 单文档；`maxConcurrent` 仍由用户控制，预算规则同样生效 |
| 超预算文档重复操作变慢 | 不常驻缓存，每次重解析 | 阈值 128 MB 覆盖绝大多数文档；可在 P2 做成可调项 |

---

## 9. 实施计划

| 阶段 | 内容 | 预估 |
|---|---|---|
| **P0** | `extract_cache` Arc 化 + `release/clear` + 代次 + 未命中先 drop 旧缓存 + 锁外解析 + 去克隆；`detect_pdf` 懒检测；`convert/ocr/line_draw` 适配；`release_pdf_cache` 命令；前端 `removeItem`/workspace cleanup 调用；`pdf-preview` 彻底 dispose | ★★★ **已完成** 约 0.5–1 天 |
| **P1** | `approx_bytes` + 128 MB 预算；`memory::release_working_memory` + 托盘隐藏释放/suspend/resume；Windows working set trim | ★★ **已完成** 约 0.5 天 |