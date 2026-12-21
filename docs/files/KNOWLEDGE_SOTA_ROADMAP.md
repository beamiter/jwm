# JWM Files 知识库模式 SOTA 进化路线图

本文档记录 JWM Files 知识库模式（`jwm_knowledge`、`jwm_content_index`、`jwm_markdown`、`jwm_pdf` 与 `jwm_files/src/knowledge_ui*`）从「高安全证据检索底座」进化为 **Linux 本地优先 SOTA 知识研究与创作工作台**（对标 Obsidian + NotebookLM + Zotero + Cursor 级本地 RAG）的架构设计、阶段路线与验收门禁。

## 架构原则

遵循 [docs/architecture.md](../architecture.md#shared-ui-components) 与 [CONTRIBUTING.md](../../CONTRIBUTING.md#ui-changes)：

1. **引擎与 UI 解耦**：检索、向量缓存、AI 协议、会话持久化、图谱算法与文档解析留在 `jwm_knowledge` / `jwm_content_index` / `jwm_markdown` / `jwm_pdf`，不引入 GTK 依赖。
2. **默认本地隐私优先，可选开放兼容**：默认走本机 Loopback Ollama；允许用户显式配置本地或自定义 OpenAI 兼容端点（`/v1/chat/completions`、`/v1/embeddings`）与可选灵活模型校验，不默认外传任何本地文档。
3. **共享 UI 优先**：GTK 表单、确认对话框、分段控件与右键菜单统一复用 `jwm_content_ui::forms` 与 `jwm_content_ui::menu`。
4. **安全与证据可验证**：保持文件句柄身份校验、乐观锁原子写回、SQLite WAL 事务、SHA-256 内容核验与可追溯来源锚点。

---

## Phase 0：P0 缺陷清零与行为一致性

目标：消除近期快速迭代遗留的数据丢失、交互误触、样式失效与索引断层。

| 编号 | 缺陷 | 根因与修复 |
| --- | --- | --- |
| KB-P0-1 | Markdown 切回预览丢失未保存编辑；切文档静默丢改 | `text_reader.rs` 预览改读编辑器实时缓冲；增加脏状态标记、标题提示与未保存保护。 |
| KB-P0-2 | Markdown 目录与 `Ctrl+F` 在渲染/编辑态失效 | 统一支持 Raw / Rendered / Edit / Split 四态的目录跳转与查找高亮。 |
| KB-P0-3 | AI「在主阅读器中定位」丢弃 PDF 页码与字节区间 | `open_local_path_in_reader` 扩展接受可选 `(page, range)` 并在打开后精确跳转高亮。 |
| KB-P0-4 | 图谱拖动画布松手误触打开节点；CJK 退化；缩放偏移 | 修复 `moved` 拖拽守卫；改用 PangoCairo 排版；光标中心缩放；预建邻接表使悬停绘制降为 $O(N+E)$；支持节点拖拽。 |
| KB-P0-5 | `[[Title]]` 双链在反向引用中不可见；YAML Frontmatter / `#tag` 未解析 | `jwm_markdown` 剥离预览中的 YAML Frontmatter、解析 YAML `tags:` 与行内 `#tag`；`backlinks` 补全 `[[Title]]` 索引与匹配。 |
| KB-P0-6 | CSS 未定义变量与徽章失配 | 修复 `browser.css` 中 `@jwm_surface_elevated` 与工具栏 `.jwm-keycap` 选择器。 |

---

## Phase 1：混合 RAG、多模型与高速向量引擎（Pillar 1）

目标：达到 Cursor / NotebookLM 级别的本地检索精度、吞吐与多轮研究体验。

1. **多轮 AI 会话持久化（`jwm_knowledge::store`）**：
   - 在 `knowledge.sqlite` 新增 `ai_threads` 与 `ai_messages` 表（版本化迁移），持久化线程标题、作用域、消息角色、内容、结构化引用元数据与时间戳。
   - 支持按空间列举、新建、切换、重命名与删除会话。
2. **上下文扩容与多轮检索改写（`jwm_knowledge::answer`）**：
   - 为流式综合模式引入独立的可扩容上下文预算（`SYNTHESIS_MAX_SOURCES = 16`、`SYNTHESIS_MAX_SOURCE_BYTES = 24_000` 字节，并保留严格原文模式的可控核验预算）。
   - 多轮追问时自动融合近轮上下文构造检索查询，避免代词/指代追问检索跑偏。
   - 增加预设研究提示模板：摘要简报（Summary）、多文档对比（Compare）、结构化提表（Extract Table）、批判审阅（Critique）、学习指南（Study Guide）。
3. **默认本地 + 可选 OpenAI 兼容协议（`jwm_knowledge::answer`）**：
   - 保留 `LocalOllamaGenerator` 作为默认隐私安全后端。
   - 新增可配置 `OpenAiCompatGenerator`（支持 Ollama `/v1`、llama.cpp server、vLLM、LM Studio 及用户显式配置的远程兼容端点），支持流式 SSE 解析、可选 API Key 与自定义模型名，解除强摘要锁定造成的易碎性。
4. **内存向量索引缓存与检索提速（`jwm_knowledge::text_index::semantic`）**：
   - 新增按空间+修订版本缓存的内存向量矩阵（`Vec<f32>` 连续扁平存储 + 8 路展开点积），避免每次语义搜索全表扫描 131 MiB SQLite BLOB；修订变更时自动失效重建。
   - 强化查询解析与 CJK 分词：修复中文双字词在 trigram 回退时被丢弃的问题，补充假名/谚文基础切分，放宽长自然语言问句长度限制，新增 `after:` / `before:` / `path:` / `-tag:` 过滤语法。

---

## Phase 2：停靠式 AI 研究工作台 UI（Pillar 1 UI）

目标：用原生集成的 NotebookLM 级停靠工作台取代单轮弹窗。

1. **右侧可折叠停靠式 AI 助手面板（`knowledge_ui/ai_panel.rs`）**：
   - 嵌入知识库主工作区右侧（快捷键 `Alt+A`），可自由收起/展开。
   - 完整显示多轮对话气泡、流式实时输出、停止生成、会话切换/新建/清空。
2. **显式作用域选择器（NotebookLM 模式）**：
   - 一键切换对话范围：`当前文档` / `当前集合` / `当前空间` / `当前搜索结果`，无需先手工搜出命中才能提问。
3. **可点击内联引用与精确跳读**：
   - 将回答中的 `[1]`、`[2]` 引用映射为可点击引用芯片，悬停展示来源摘要，点击直接定位主阅读器并跳到精确 PDF 页码或文本行/高亮范围。
4. **研究快捷指令与一键沉淀**：
   - 一键触发「总结简报」「对比要点」「提取表格」「生成学习指南」预设；支持「存为新笔记」将高质量回答直接落盘到当前空间并加入集合。

---

## Phase 3：统一阅读器与 Obsidian/Zotero 级创作工作室（Pillar 2）

目标：打通「已收藏阅读器」与「来源浏览器预览」的能力断层，提升长文档与笔记创作上限。

1. **Obsidian 级 Markdown 创作体验**：
   - 升级为 **原文 / 渲染 / 编辑 / 实时分屏** 四态切换；分屏模式防抖（150 ms）实时渲染编辑器当前内容。
   - 增强 `jwm_markdown` 渲染：YAML Frontmatter 折叠信息条、Obsidian Callouts（`> [!NOTE|TIP|WARNING|IMPORTANT|CAUTION]`）、围栏代码块语言标识与语法着色、可点击链接/双链样式、基础表格对齐美化。
   - 编辑器内置 `[[` 双链自动补全弹窗与 `#` 标签自动补全弹窗；离开未保存文档前弹出确认（复用 `jwm_content_ui::forms::present_confirmation`）。
2. **代码阅读器升级（`knowledge_ui/code.rs` & `text_reader.rs`）**：
   - 复用 `jwm_markdown::highlight` 为已收藏源代码提供真实语法高亮与行号侧边栏（gutter），直接对应代码行摘录范围。
3. **Zotero 级 PDF 阅读器升级（`knowledge_ui/pdf.rs`）**：
   - 新增整本 PDF 不区分大小写搜索（支持上/下一个匹配、匹配计数与自动翻页高亮）。
   - 支持缩放时按目标 DPI 重新光栅化（告别 250% 模糊拉伸）、滚轮/键盘翻页（`PageUp`/`PageDown`）、当前页**全部已保存摘录**持久化高亮叠加、以及 PDF 矩形区域框选摘录。
4. **统一媒体与图片工具**：
   - 将已有的图片旋转/网格/背景/平移与媒体倍速/AB 循环/逐帧能力逐步收口至共享组件，消除双套 UI 漂移。

---

## Phase 4：图谱持久化、工作空间收口与共享 UI 治理（Pillar 3 & 4）

1. **知识图谱深度升级**：
   - 突破 256 节点上限（支持 1,000+ 节点）、纳入已索引未收藏文件选项、避免打开时双次同步读盘；增加节点搜索/过滤、孤立节点筛选、社区/标签聚类着色与右键菜单（聚焦 1-跳、打开原文、复制引用）。
2. **工作空间会话持久化与 Inspector 统一**：
   - 持久化 Knowledge `TabState`（活动空间、集合、文档、PDF 页码、缩放与侧栏状态）。
   - 将大纲、反向引用、摘录、AI 助手与元数据整合为清晰的右侧 Inspector 标签页。
   - 清理 `knowledge_ui` 剩余原始 `gtk::Dialog` 与 Popover，统一迁移至 `jwm_content_ui::forms` 与 `jwm_content_ui::menu`。
   - 补充空间/集合重命名与删除、标签浏览器、每日笔记（Daily Note）与用户模板。

---

## Phase 5：多格式与多模态扩展（Pillar 5）

1. 扩展 `image_workspace` 支持 WebP / SVG / GIF / TIFF 等格式。
2. 引入 DOCX / EPUB / HTML 正文提取与网页本地快照（Web Clipper）。
3. 支持 PDF 已有批注读取、Markdown/BibTeX 摘录导出，以及图片 EXIF/音视频转写纳入知识索引。

---

## 验收门禁

每阶段合并前均需通过：
1. `cargo test --locked --manifest-path crates/jwm_markdown/Cargo.toml`
2. `cargo test --locked --manifest-path crates/jwm_content_index/Cargo.toml`
3. `cargo test --locked --manifest-path crates/jwm_knowledge/Cargo.toml --all-features`
4. `cargo test --locked --manifest-path crates/jwm_files/Cargo.toml --lib`
5. `cargo clippy --locked --manifest-path <crate>/Cargo.toml --all-targets --no-deps -- -D warnings`
6. 私有 Xvfb/GTK4 验收测试（`GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=test dbus-run-session -- xvfb-run -a ...`），覆盖 CSS 零警告、Markdown 分屏与脏状态、AI 面板与引用跳读、图谱拖拽与 PangoCairo 渲染。
