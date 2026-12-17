# PDF 水印过滤（Watermark Removal）设计方案

状态：**已实施**（P0 / P1 已完成，P2 未开始；按用户要求**默认关闭**）
关联：`src-tauri/src/core/{watermark(新增),convert,ocr,grid_rebuild,extract_cache,line_draw}.rs`、
`src-tauri/src/models.rs`、`src-tauri/src/lib.rs`、
`src/views/settings.tsx`、`src/lib/types.ts`、`src/i18n/translations.ts`
前置阅读：`docs/design/00010_pdf-exclude-region.md`（排除区域）、
`docs/design/00013_pdf-line-break-mode.md`（段落策略）、
`docs/design/00017_text-processing-optimizations.md`（OCR 文本清洗）

---

## 1. 需求

解析 PDF 文本时，页面上的**水印**（"内部资料 严禁外传"、"CONFIDENTIAL"、公司 Logo 文字、
试用版水印等）目前会和正文一起被提取进 Markdown，污染正文与后续的 **Markdown → Excel** 导出。
需要实现：

- **默认关闭**、可在设置中开启的**水印自动过滤**（`stripWatermark`，默认 `false`）；
- 原生文本型 PDF 输出中不含水印文字（包括正文页、表格页）；
- 扫描件 / OCR 页尽量过滤（提示词 + 文本后处理）；
- 对正常内容**零误删**优先于"尽量多删"：不确定时不删，用户可用现有的排除区域（00010）或自定义关键词兜底；
- 关闭该开关（默认）时输出与改动前**逐字符一致**。

---

## 2. 现状：水印从哪些路径漏出来

当前 `extract_cache::extract_fresh`（`extract_cache.rs:94-113`）一次性拿到两份数据并缓存：

```
FullExtraction
├─ pages: Vec<PageMarkdown>          ← pdf-inspector::extract_pages_markdown
│    └─ 每页 markdown（含表格页的 GFM 表格、页眉页脚剥离结果）
├─ items: Vec<TextItem>              ← pdf-inspector::extract_text_with_positions
│    └─ 带坐标/字体/颜色/旋转/字号 的文本项（核心可利用信号）
├─ page_markdowns / line_meta        ← grid_rebuild::rebuild_pages 的行重建结果
└─ pages_with_tables / pages_with_columns / needs_ocr_flags
```

水印分别在三条通道漏出：

| 通道 | 水印形态 | 现状 | 可过滤粒度 |
|---|---|---|---|
| **文本页 · 非表格页**（`grid_rebuild` 重建） | 文本型水印（斜向/平铺/浅灰/大字） | 作为普通 `TextItem` 参与行重建 | **item 级**：`TextItem` 含 `rotation` / `fill_color` / `font_size` / `font`，最可控 |
| **文本页 · 表格页** | 同上 | 直接采用 pdf-inspector 产出的整页 GFM 表格 markdown，**不经过** `grid_rebuild` | 只剩**文本级**：按检测出的水印字符串精确剥离表格单元格/整行 |
| **OCR 页**（扫描件 / `forceLocal` / `forceAi`） | 印在图像像素里的斜向/平铺水印，被 PaddleOCR / AI Vision 识别成文字 | 结果直接进入该页 markdown | 提示词 + **文本级**后处理（无样式信息） |
| **Draw-table**（`line_draw.rs:1012-1025`） | 文本型水印落在用户画的列范围内 | 直接取 `items` 切列 | item 级，复用同一份判定 |
| **Markdown → Excel** | 无独立通道，读取转换后的 `.md` | 随上述过滤自动生效 | — |

关键结论（已核对 pdf-inspector 1.25.2 源码）：

1. pdf-inspector 只内置了**重复页眉页脚**剥离（`MarkdownOptions::strip_headers_footers`，
   `markdown/mod.rs:1293`），**没有任何水印检测逻辑**；
2. `TextItem`（`types.rs:376-554`）已经带齐判定水印所需的全部信号：
   - `rotation: f32` —— 基线旋转角度（逆时针、归一化到 `[0,360)`）。文档明确说明斜向水印会
     报告**小数角度**（如 45°/30°），且"整页文本以旋转为主"时提取器会把坐标系转正，让正文
     读作 `0`，所以斜向水印不会被页面方向干扰；
   - `fill_color: Option<[u8; 3]>` —— 填充色 sRGB，浅灰/近白水印可直接量化；
   - `font_size: f32` —— 大字水印可与全文字号中位数比较；
   - `font: String` —— 字体名（"Watermark" 等提示）；
   - `render_mode: Option<u8>` —— 3/7 为不可见文字（OCR 文本层常见），水印判定时**不**误当水印删；
   - `x / y / width / height / page` —— 跨页重复与位置一致性判定；
3. **没有**透明度（`ExtGState /ca`）字段：水印若用"黑色 + 8% alpha"绘制，`fill_color` 仍是黑色，
   只能靠旋转 / 重复 / 超大字号兜底（见 §9 限制 1）。

---

## 3. 水印形态与判定信号

| # | 常见形态 | 可用信号 | 处理 |
|---|---|---|---|
| 1 | 45°/30° 斜向文字水印（"内部资料"、"CONFIDENTIAL"） | `rotation` 偏离 0/90/180/270 | 强信号，主力规则 |
| 2 | 整页平铺 / 每页同一位置的重复文字 | 规范化文本跨页出现次数 + 坐标一致 | 强信号 |
| 3 | 浅灰 / 近白大字背景字 | `fill_color` 亮度高 + 超大字号 | 需与 1/2 组合，避免误删白字标题 |
| 4 | 页边竖排/倒置印章 | `rotation` ≈ 90/270/180 + 大字 + 浅色 + 重复 | 组合规则 |
| 5 | 黑色 + 透明度的水印 | 无 color 信号，仅几何/重复 | 旋转/重复可命中；平铺横排纯透明会漏（限制 1） |
| 6 | 图片 / Logo 水印（PNG/矢量） | 文本页：不进 markdown（只有图像占位被 `include_images:false` 关闭）；OCR 页：成为像素 | 文本页天然无影响；OCR 页靠提示词/后处理 |
| 7 | 用户明确知道的水印文字 | 自定义关键词列表 | 确定性兜底，单页横排黑色水印的可靠手段 |

---

## 4. 总体方案

```
                    extract_cache（保持原样，缓存未过滤结果）
                                   │
              watermark::scan(&ext.items, page_count, &options)
                                   │
                 ┌─────────────────┴──────────────────┐
                 │ WatermarkScan                       │
                 │  drop_item_indices: HashSet<usize>  │ ← item 级
                 │  texts: Vec<String>                 │ ← 规范化水印字符串
                 └─────────────────┬──────────────────┘
        ┌──────────────────────────┼───────────────────────────────┐
        ▼                          ▼                               ▼
  文本页（非表格/表格）         OCR 页 markdown              Draw-table / 图像表格
  ┌──────────────────────┐   ┌──────────────────────┐   ┌─────────────────────┐
  │ 非表格：剔除 items 后 │   │ finish 后按 texts    │   │ 取到 items 后先剔除 │
  │ 重新行重建            │   │ 剥离同内容行/单元格   │   │ 水印 items 再切列   │
  │ 表格：对有水印命中的页│   │ + AI 提示词要求忽略水印│   │                     │
  │ 做 texts 文本级剥离   │   └──────────────────────┘   └─────────────────────┘
  └──────────────────────┘
        │
        ▼
   paragraph::apply（段落合并）→ 文档拼装
```

四条设计原则：

1. **不改缓存**：`extract_cache::FullExtraction` 始终存原始结果，`scan` 每次在克隆上重算
   （纯内存遍历，微秒级），保证开关 `stripWatermark` 切换无需重新解码 PDF，也与 00010 排除区域的
   "过滤绝不写回缓存"约定一致。
2. **item 级优先、文本级兜底**：能拿到 `TextItem` 的通道一律删 item（保留表格结构、行列对齐、
   段落行几何 `LineMeta`）；表格页与 OCR 页拿不到可靠几何，退化到按检测出的水印字符串剥离。
3. **文档级统计 + 保守判定**：重复次数、正文字号中位数都依赖全篇；单信号易误判的组合一律要求
   至少一个强信号（详见 §5.3），宁可漏删。
4. **顺序与 00010 一致**：OCR 路由判定（`merge_ocr_pages` / `start_session` 空页判定）仍在过滤**之前**
   基于未过滤 markdown 进行，排除区域与水印过滤在克隆结果上叠加，最后才做段落策略。

---

## 5. 检测算法（新模块 `core/watermark.rs`）

### 5.1 数据结构

```rust
/// 水印过滤选项（来自 AppSettings + 可选关键词）。
#[derive(Debug, Clone, Default)]
pub struct WatermarkOptions {
  pub enabled: bool,
  /// 自定义水印关键词（子串匹配、大小写不敏感）。命中即删，确定性兜底。
  pub keywords: Vec<String>,
}

/// 一次全文档扫描的结果。
#[derive(Debug, Clone, Default)]
pub struct WatermarkScan {
  /// 被判定为水印的 items 下标（对应传入切片，便于 O(1) 过滤）。
  pub drop_indices: HashSet<usize>,
  /// 被删文本的规范化形式（去空白、小写），供表格页 / OCR 页做文本级剥离。
  pub texts: Vec<String>,
  pub removed_items: usize,
  pub removed_chars: usize,
  /// 出现水印的页码（1-indexed，供状态栏/调试提示，P1）。
  pub pages: Vec<u32>,
}

impl WatermarkScan {
  pub fn is_empty(&self) -> bool;
}

/// 核心入口：全文档一次性扫描（页数/含文本页数由 items 自身推导）。
pub fn scan(items: &[TextItem], opts: &WatermarkOptions) -> WatermarkScan;

/// 返回剔除水印项后的新 Vec（保序、保留元数据）。
pub fn filter_items(items: &[TextItem], scan: &WatermarkScan) -> Vec<TextItem>;

/// 文本级剥离：用于表格页 / OCR 页 / 已合并的段落文本。
pub fn strip_markdown(markdown: &str, texts: &[String]) -> String;
```

### 5.2 文档级统计（`scan` 第一步）

| 统计量 | 计算方式 |
|---|---|
| `pages_with_text` | 至少有 1 个 `ItemType::Text` 的页数 |
| `body_font` | 所有 `\|rot\| ≤ 5°` 且 `font_size > 0` 的 Text 项的 `font_size`，按字符数加权**中位数**（鲁棒，不受少量超大字水印影响） |
| `repeated: HashMap<String, RepeatInfo>` | 规范化文本（`trim` + 合并空白 + 小写，避免引入新依赖；长度 `2..=60` 字符）→ 出现页集合 + 每页 bbox 中心 |
| `anchored` | 该文本出现页数 ≥ 2 且 ≥60% 的出现页 bbox 中心在横/纵方向偏差均 ≤ 24pt |

`repeated` 判定阈值：出现在 `≥ max(2, ceil(pages_with_text × 0.5))` 个页面上。
单页文档 `pages_with_text < 2` 时重复信号整体失效，只依赖旋转/关键词/字体名。

### 5.3 判定规则（按顺序，命中任一即判为水印）

常量（`watermark.rs` 顶部集中定义，便于调参）：

```rust
const AXIS_TOL_DEG: f32 = 5.0;        // 偏离 0/90/180/270 超过该角度视为斜向
const PALE_LUM: f32 = 190.0;          // 浅色阈值（0..255，Rec.601 亮度）
const VERY_PALE_LUM: f32 = 225.0;     // 近白阈值
const OVERSIZE_RATIO: f32 = 1.6;      // 字号 ≥ body_font × 1.6
const OVERSIZE_MIN_EXTRA: f32 = 6.0;  // 且 ≥ body_font + 6pt
const ANCHOR_TOL_PT: f64 = 24.0;
const ANCHOR_RATIO: f64 = 0.6;
```

先排除不可见文字（`render_mode == Some(3 | 7)`）和空文本项——它们不影响阅读，也不应被当作水印
（OCR 文本层是 3）。

| 规则 | 条件（全部满足） | 覆盖形态 |
|---|---|---|
| **R0 关键词** | `opts.keywords` 任一非空关键词是规范化文本的子串（大小写不敏感） | 用户指定兜底 |
| **R1 斜向** | `axis_distance(rotation) > AXIS_TOL_DEG` **且**（`pale` 或 `oversized` 或 `repeated`） | 形态 1、3、4 |
| **R2 重复平铺** | `repeated` 且 `anchored` 且（`pale` 或 `oversized`） | 形态 2、3 |
| **R3 竖排/倒置印章** | `rotation` 在 90/180/270 的 `±3°` 内 **且** `oversized` **且** `pale` **且** `repeated` | 形态 4 |
| **R4 字体提示** | `font` 小写含 `watermark` / `wm-` / `water` 词元 **且**（`pale` 或 `repeated`） | 传统水印字体 |

其中：

- `axis_distance(rot) = min(|rot mod 90|, 90 - |rot mod 90|)`：0/90/180/270 视为轴向（正文/竖排/倒置），
  45° 水印得 45，30° 得 30；旋转为主的页面已被提取器转正，正文仍为 0；
- `pale`：`fill_color` 亮度 `0.299R + 0.587G + 0.114B ≥ PALE_LUM`；`fill_color == None` 时不判 pale；
- `oversized`：`font_size ≥ body_font × OVERSIZE_RATIO && font_size ≥ body_font + OVERSIZE_MIN_EXTRA`；
- `repeated` / `anchored` 见 §5.2。

**为什么不把"浅色"或"超大"单独作为条件**：

- 白色/近白大标题（深色 banner 上的白字）只满足 pale + oversized，但**不斜、不重复** → 不命中，保留；
- 浅灰图注/脚注只满足 pale → 保留；
- 图表里 45° 的小字号刻度标签（正常颜色）只满足斜向，不满足 pale/oversized/repeated → 保留；
- 单页横排的黑色/深灰水印无法与标题区分 → **不删**，交给关键词（R0）或排除区域（00010）。

因此单页文档中真正命中的主要是：斜向水印（通常同时是浅色或大字）、字体提示、用户关键词。
这也符合"宁可漏删不可误删"的原则。

### 5.4 文本级剥离 `strip_markdown`

仅当 `texts` 非空时执行；对逐行处理：

1. 跳过代码围栏（```` ``` ```` / `~~~`）内部内容，避免误改代码；
2. **普通行**：`normalize(line)` 等于任一 `texts[k]`（或整行只由某个水印词重复构成）→ 整行删除；
3. **GFM 表行**（`trim_start().starts_with('|')`）：按未转义 `|` 切分单元格，
   单元格规范化后等于任一水印词 → 置空并丢弃该单元格文本；整行全空则删除该行；
   表头行被清空单元格时不破坏 `|---|` 分隔行；
4. 合并连续空行，保持其余内容逐字符不变。

用于：表格页（该页有 item 命中时）、`ocr.rs::finish_session` 中 OCR 页 markdown（在 `paragraph::apply`
之前逐页剥离）、以及 `draw-table` 输出的 GFM 表格（若其上游未做 item 过滤）。

### 5.5 伪代码

```rust
pub fn scan(items: &[TextItem], opts: &WatermarkOptions) -> WatermarkScan {
  if !opts.enabled { return WatermarkScan::default(); }
  let stats = DocStats::build(items); // body_font / repeated / anchored / pages_with_text
  let mut scan = WatermarkScan::default();
  for (idx, it) in items.iter().enumerate() {
    if !matches!(it.item_type, ItemType::Text) || it.text.trim().is_empty() { continue; }
    if matches!(it.render_mode, Some(3) | Some(7)) { continue; }
    let norm = normalize(&it.text);
    let pale = is_pale(it.fill_color);
    let oversized = stats.is_oversized(it.font_size);
    let repeated = stats.is_repeated(&norm);
    let anchored = stats.is_anchored(&norm);
    let hit = keyword_hit(&norm, &opts.keywords)                                 // R0
      || (axis_distance(it.rotation) > AXIS_TOL_DEG && (pale || oversized || repeated)) // R1
      || (repeated && anchored && (pale || oversized))                           // R2
      || (is_vertical_or_upside_down(it.rotation) && oversized && pale && repeated) // R3
      || (font_hint(&it.font) && (pale || repeated));                            // R4
    if hit {
      scan.drop_indices.insert(idx);
      scan.removed_items += 1;
      scan.removed_chars += it.text.chars().count();
      scan.pages.push(it.page);
      push_unique(&mut scan.texts, norm);
    }
  }
  scan.pages.sort_unstable(); scan.pages.dedup();
  scan
}
```

复杂度 O(N)，N 为文本项总数（典型 10³–10⁵），耗时在亚毫秒级。

---

## 6. 接入点与改造清单

### 6.1 统一重建入口（`grid_rebuild.rs`）

现有 `rebuild_pages_excluding`（`grid_rebuild.rs:115-171`）已经做了"按页判断是否重建"的完整分流，
把它泛化为同时接受水印 drop 集合：

```rust
/// 排除矩形 + 水印 item 下标 的合并过滤版本；两者都为空时与原输出逐字节一致。
pub fn rebuild_pages_filtered(
  page_markdowns: &[String],
  line_meta: &[Vec<LineMeta>],
  items: &[TextItem],
  pages_with_tables: &[u32],
  needs_ocr_flags: &[bool],
  exclusions: Option<&ExcludeRegions>,
  drop_indices: &HashSet<usize>,
  watermark_texts: &[String],
  separator: &str,
) -> Vec<PageText>
```

逐页逻辑：

1. 先套排除区域（`region_exclude::filter_items`），再剔除 `drop_indices` 对应项；
2. 本页既无排除也无水印命中 → 完全走缓存原值（**零变化**，携带原 `line_meta`）；
3. 受影响且 `needs_ocr` → 保留原 markdown（OCR 页内容来自图像，不在文本层处理）；
4. 受影响且 `has_table` → 保留原 GFM 表格 markdown，对**本页有 item 命中**的页执行
   `watermark::strip_markdown(&md, watermark_texts)`（文本级剥离单元格，不破坏表格结构）；
5. 受影响非表格页 → 用剩余 items 重新 `lines_to_markdown_with_meta`；
6. 表页在"仅水印命中"场景下走 `strip_markdown` 而不是 `lines_to_table_markdown`
   （后者会丢掉表头/合并单元格细节；00010 的排除场景仍维持现有重建表格逻辑不变）。

`rebuild_pages_excluding` 可保留为薄封装或由调用方统一改走 `rebuild_pages_filtered`。

### 6.2 文本转换路径（`convert.rs`）

`convert_pdf`（`convert.rs:52-125`）在拿到 `ext` 之后、`paragraph::apply` 之前：

```rust
let scan = watermark::scan(&ext.items, page_count, &WatermarkOptions {
  enabled: strip_watermark,
  keywords: watermark_keywords.clone(),
});
```

- `scan.is_empty()` 且无 exclusions → 走现有快速路径（除开关参数外零改动）；
- 否则调用 `grid_rebuild::rebuild_pages_filtered(...)`，同时兼容 exclusions 与水印。

`lib.rs::convert_pdf`（`lib.rs:128-151`）已读取 `settings`（`:134-137`），新增传入
`strip_watermark` 与 `watermark_keywords`。`detect_pdf` 不改变输出（只影响 OCR 路由，按 §4 原则保持
未过滤判定）。

### 6.3 Hybrid 会话路径（`ocr.rs`）

`start_session`（`ocr.rs:792-957`）在 `page_markdowns` / `line_meta` 计算处（`:875-905`）与
`convert.rs` 完全同构地套用 `watermark::scan` + `rebuild_pages_filtered`；`app_settings` 已在
`:830` 读取，直接取 `strip_watermark` / `watermark_keywords`。

`HybridSession` 新增字段 `watermark_texts: Vec<String>`，在 `finish_session` 组装前对每个 **OCR 页**
的 markdown 做 `watermark::strip_markdown`（仅当 `watermark_texts` 非空）；这样扫描件与文本页混排的
文档，水印文字在文本页被识别后，OCR 页里被识别出的同一水印也会被剥掉。

AI OCR 提示词（P1）：在 `ocr.rs` 内置默认提示词尾部追加一句"忽略页面中的水印文字（半透明、斜向、
重复出现的文字），不要输出到结果中"；用户自定义了 `aiOcrPrompt` 时不覆盖用户内容，仅在 Settings
说明中提示可自行添加。

### 6.4 Draw-table 路径（`line_draw.rs`）

`extract_tables_from_draw_lines` 在取到 `items` 后（`line_draw.rs:1012-1025`）：

```rust
let items = if strip_watermark {
  let scan = watermark::scan(&items, page_count, &opts);
  watermark::filter_items(&items, &scan)
} else { items };
```

之后照常转换为 `TextElement` 切列。`ocr.rs::recognize_image_to_table` / 图像表格无样式信息，不处理。

### 6.5 配置与数据模型

`models.rs::AppSettings` 新增（`#[serde(default)]`，旧配置缺字段时默认关闭）：

```rust
/// 过滤 PDF 中的文字水印（斜向/平铺/浅色大字等），见 docs/design/00023。
pub strip_watermark: bool,          // 默认 false
/// 自定义水印关键词（子串匹配，大小写不敏感），命中即删除。
#[serde(default)]
pub watermark_keywords: Vec<String>, // 默认空
```

`ConvertResult`（P1 可选）：新增 `#[serde(skip_serializing_if = "Option::is_none")] watermark_removed: Option<WatermarkSummary>`
（`items`, `pages`），状态栏/完成 toast 可提示"已过滤 N 处水印"，不新增前端必需字段。

### 6.6 前端设置项

- `src/lib/types.ts`：`AppSettings` 增加 `stripWatermark?: boolean`、`watermarkKeywords?: string[]`；
- `src/views/settings.tsx`：
  - 状态 `stripWatermark`（默认 `false`）、`watermarkKeywords`（文本域，保存时按换行/逗号切分为 `string[]`），加载/保存/导入回填
    （`:275-340` 附近、`:420-424` 提交对象）；
  - 放在"文本与换行"卡片（`settings-textSep`，`:877-898`）`ParagraphModeSettingsPanel` 之后新增
    `WatermarkSettingsPanel`：一个开关行 + 一个关键词输入（逗号/换行分隔文本域，失焦切分为数组）；
  - dirty 标识加入 `textSep` 分组（`:218`）及保存栏提示列表；
- `src/i18n/translations.ts` 同时新增 en / zh：
  `settings.stripWatermark` / `settings.stripWatermarkDesc` /
  `settings.watermarkKeywords` / `settings.watermarkKeywordsDesc` / `settings.watermarkKeywordsPlaceholder`；
- 配置导出/导入（`config_transfer.rs`）走 `AppSettings` 整体序列化，自动包含无需额外改动。

---

## 7. 验收标准

1. **斜向水印**：含 45° "内部资料"/"CONFIDENTIAL" 水印的文本型 PDF，转换结果不含水印文字；
   正常正文、标题、表格完整。
2. **平铺/重复水印**：每页重复浅灰或大字水印被过滤；仅在某些页出现且样式正常的内容不被误删。
3. **表格页水印**：表格页上的水印从对应单元格/行剥离，表格行列数与表头保持正确。
4. **零误删回归**：无水印文档（含白字 banner、浅灰脚注、旋转图表刻度、代码块）开启过滤后输出与
   改动前**逐字符一致**；`stripWatermark = false`（默认）时任何文档与改动前逐字符一致。
5. **单页保守**：单页横排灰色大字（非斜、非重复、非关键词）不被误删；加入关键词后立即被删。
6. **OCR 混排**：文本页 + 扫描页混排文档中，OCR 页识别出的同文本水印行被剥离。
7. **Draw-table**：画线提取的表格不再包含落在列内的文本水印。
8. **缓存与开关**：切换 `stripWatermark` 后无需重新解码 PDF（`cacheExtractedText` 场景下转换瞬时完成），
   缓存内容未被过滤污染。
9. **测试**：`watermark.rs` 单元测试（旋转角判断、浅色判定、重复/锚定阈值、单页保守、strip_markdown
   普通行/表格行/代码块、关闭时为空扫描）+ `rebuild_pages_filtered` 与 `rebuild_pages` 无命中时等价比对；
   `cargo test` 全绿；`pnpm exec tsc --noEmit` 通过。

---

## 8. 单元测试清单（`core/watermark.rs`）

- `axis_distance`：0/90/180/270 → 0；45 → 45；358 → 2；
- R1：45°+浅色/大字/重复命中；45°+正常颜色+小字号+单页不命中；
- R2：两页以上重复+同位置+浅色命中；重复但位置不同不命中；页数不足不命中；
- R3：90° 大字浅色且重复命中；
- R4：font = "ABCDEF+Watermark" + 浅色命中；
- R0：关键词大小写不敏感、子串命中；
- 不可见文字（`render_mode = Some(3)`）永不判为水印；
- `strip_markdown`：普通整行、GFM 单元格、表头清空、代码围栏内不动、空 texts 原样返回；
- `scan` 关闭时返回空 `WatermarkScan`，`filter_items` 逐项一致。

---

## 9. 已知限制与待定项

1. **透明度不可见**：`TextItem` 不暴露 `ExtGState /ca` 透明度；"黑色 + 低 alpha"横排平铺水印
   若不满足旋转/重复/大字条件会漏删。兜底：自定义关键词或排除区域。若后续 `pdf-inspector` 暴露
   透明度字段，可在 `is_pale` 旁增加 `alpha ≤ 0.15` 信号（不改接口）。
2. **单页横排水印**：无法与正文标题可靠区分，默认不删；靠关键词（R0）或排除区域。
3. **OCR 页本地引擎**：PaddleOCR 对斜向水印常输出乱码/片段，与文本页水印字符串不一致时文本级剥离
   命中率有限；本地模式下不另做低置信度/跨页重复启发式（列为 P2），AI Vision 模式靠提示词。
4. **图片/Logo 水印**：文本页不进 Markdown（无需处理）；扫描件是像素级内容，不做图像修复（inpaint）。
5. **页眉页脚重叠**：若某文档把浅色重复页脚当作水印规则命中，会与页眉页脚剥离重叠——结果都是删除，
   无害；若把合法浅灰重复脚注误删，可关闭开关或反馈阈值。P1 可结合页面上下 8% 区域区分"页眉页脚"
   与"水印"，进一步降低误删。
6. **仅水印文本层的扫描页**：OCR 路由仍基于未过滤 markdown（与 00010 一致），此类页不会被自动判为
   "空页需 OCR"；`force` 模式下正常 OCR 并做文本级剥离。
7. **水印在 `pages_with_columns` 多栏页**：`paragraph::apply` 本就跳过列页，水印行在 `grid_rebuild`
   重建阶段已按 item 删除，不受影响。

---

## 10. 实施计划

| 阶段 | 内容 | 预估 |
|---|---|---|
| **P0** | 新增 `core/watermark.rs`（scan / filter_items / strip_markdown + 单测）；`grid_rebuild::rebuild_pages_filtered`；`convert.rs` 与 `ocr.rs::start_session` 接入；`AppSettings.strip_watermark`（默认 false）；`settings.tsx` 开关 + i18n；`docs/index.md` 功能条目 | ★★★ **已完成** 约 0.5–1 天 |
| **P1** | `watermark_keywords` 设置与 UI；`line_draw.rs` 接入；`HybridSession.watermark_texts` 对 OCR 页 `strip_markdown`；AI OCR 默认提示词补充水印忽略 | ★★ **已完成** 约 0.5 天 |
| **P2** | 页眉页脚区域区分（降低浅色重复脚注误删）；本地 OCR 跨页重复短行启发式；根据真实样本调优阈值/补充规则 | ★ 约 0.5 天 |