# JWM Viewer 大型 TIFF / JPEG 高性能解码专项方案

日期：2026-12-02（北京时间）。状态：**设计与验收协议，尚未实现的新能力不得视为已通过验收**。

区域代码核查基线：[`edd2bd22b06edad26eb9e7de4a41c1356c818507`](https://github.com/beamiter/jwm/commit/edd2bd22b06edad26eb9e7de4a41c1356c818507)。发布整合基线为 `master` [`98a51a0aeebb3133d4599108bd3d991aa8171701`](https://github.com/beamiter/jwm/commit/98a51a0aeebb3133d4599108bd3d991aa8171701)，包含并发的 Files 搜索验收、原始证据及 X11 焦点修复；这些变更未改变本专项的 Viewer/图像解码基线。本专项定义后续设计，不引入 TIFF/JPEG 新解码实现，也不更改现有依赖或资源限制。本方案延续 [Visible source regions](../../crates/jwm_apps/src/viewer/REGION_RENDERING.md)，并为后续独立实现提供决策、接口、预算和放行条件。

## 1. 技术决策

**TIFF 优先利用文件已有的 tile、strip 和缩略层；JPEG 优先复用现有 native shim，增加流式输入、合并扫描和有界缓存。持续低延迟浏览由已解码图块或金字塔提供。** 二者共用调度、身份校验、色彩、缓存和显示接口，但不能对外宣称相同的源文件随机访问能力。

推荐实施顺序：

1. 把现有 BMP/PNM 抽象为 `DirectRows`，补齐能力与成本描述，保持现有真实像素门禁。
2. 用 libtiff 低层接口实现 tiled TIFF/BigTIFF，以及工作集符合预算的 strip TIFF。优先读取经确认属于同一页的原生金字塔层。
3. 扩展 `jwm_content_image` 已有 JPEG C shim：基于固定文件描述符的 `pread` 输入、缩放 IDCT、一次扫描服务一个视口的多个显示图块。
4. 增加按字节计费的 native-block/display-cell 缓存；需要反复浏览时，再用一次顺序解码构建私有无损图块与缩略层。
5. 渐进式 JPEG、大型压缩 strip、高位深特殊色彩和 restart-index 加速，按独立能力逐项放行；预算不足时明确返回原因。

SOTA 在本专项中的含义是：**能力如实报告、首次代价可解释、交互受控、原尺寸像素可证明、总资源可核算、故障可恢复**。本文件不以未经同机比较的“最快”或“比其他 Viewer 快若干倍”作为结论。

## 2. 已有基础与证据边界

### 2.1 当前代码已具备什么

| 位置 | 核查到的能力 | 对本方案的约束 |
| --- | --- | --- |
| `viewer/region.rs` | 大于 16 Mi 像素的 P5/P6（maxval 255）、DIB40 BI_RGB24/32 BMP；固定 FD 的按行定位读取；最大单轴 65,536 | 当前 `Header` 不是通用格式描述；`Plan` 只有 x/y/width/height/step |
| `viewer/tiles.rs` | 512-sample cells、二次幂 LOD、中心优先、1-sample halo；最多 48 cells；一个在途区域任务 | 当前缓存按插入顺序淘汰，不是按访问更新的 LRU，也未按实际字节统筹所有缓存 |
| `viewer/worker.rs` | 每次请求一个受限子进程；固定源 FD；最终 memfd 回包；退出后密封与校验 | 当前不支持持久会话、多帧流、缓存构建 scratch FD |
| `jwm_content_image/src/scaled_jpeg.c`、`native_jpeg.rs` | baseline single-scan JPEG 的 1/2、1/4、1/8 reduced IDCT；C 内捕获错误跳转 | 输入是完整内存字节；没有大型 FD 流式 ROI；不能把已有缩放功能当作 192 MP JPEG 支持 |
| `jwm_content_image/src/lib.rs` | 共享预览限制：输入 8 MiB、8,388,608 像素、单轴 8192 | 新大图路径另设入口，保留 Quick Preview 的限制 |
| `viewer.rs::decode_source` | 普通整图回退；单轴 32,768、64 Mi 像素及工作集检查 | 大图解码失败后不得无条件回退整图分配 |
| `jwm_content_image/src/disk_cache.rs` | 可选跨进程 raster cache；单条 4 MiB、总计 128 MiB、256 条 | 它是小图缓存，不是大图金字塔；不要直接放大常量代替新设计 |
| `jwm_content_core::FileVersion` | dev/inode/size/mtime/ctime 及纳秒字段 | 是文件版本检测，不是内容散列或不可变快照 |

相关本地来源：[区域代码][R1]、[图块调度][R2]、[worker][R3]、[共享图像库][R4]、[JPEG shim][R5]、[缓存][R6]。Viewer 当前使用 **Cairo/softbuffer**；性能阶段应记录 surface 准备、合成与呈现，不能把 GPU texture upload 写成已存在的步骤。

当前 Region worker 的 `RLIMIT_AS` 为 256 MiB、CPU 为 2 s、父进程 wall deadline 为 3 s。完整 display/crop 为 512 MiB、7 s CPU、8 s wall。现有进程内计数器允许总计 8 个 worker、后台最多 6 个，但它不是跨 Viewer 进程的系统资源配额。`Tiles` 自身仍只有一个在途请求。[R3]

### 2.2 54.4 MiB 到底证明了什么

[已有验收摘要][R7]记录两张 16,000×12,000 PPM/BMP 的 debug Viewer 峰值 RSS 为 **54.4 MiB**，worker 每 5 ms 抽样最高 RSS 为 **16.0 MiB**。样本在私有 tmpfs 生成并预热；原尺寸、平移、旋转、镜像每阶段检查 2,304 个精确像素，同时覆盖过期进程回收和源替换失效。[R8]

必须保留以下证据限定：

- 这是 BMP/PNM 的历史结果；第 2.3 节另列本次同场景的新运行。TIFF/JPEG 解码基准尚未运行，54.4 MiB 仅代表原报告场景。
- Viewer `VmHWM` 与抽样 worker 峰值不能相加后称为同时进程树峰值；抽样也可能遗漏短暂峰值。
- `workflow_seconds` 包含交互及检查，不是首次打开延迟；tmpfs 热源不能代表冷 SSD。
- 原始 `artifacts/content-suite/twelfth` 不在本次检出的跟踪文件内。当前脚本的 Viewer RSS 断言是 `<240 MiB`，不是每次必须达到 54.4 MiB。
- 当前 CI 的 native artifacts 只在失败时上传；新专项必须同时保留成功的机器可读记录。[R9]

### 2.3 本次发布前的 BMP/PNM 复验

提交 `a93d30f34edd72ea4a0921ad82508ceb50dc41a4` 的 [Native applications 作业](https://github.com/beamiter/jwm/actions/runs/46805171190/job/143201249630) 首次运行通过全部原生验收，原始日志包含 `region_native.py` 的完整 JSON：

| 格式 | Viewer 内核 VmHWM | 换算 MiB | worker 抽样峰值 | 换算 MiB |
| --- | ---: | ---: | ---: | ---: |
| PPM | 52,144 KiB | 50.92 | 16,388 KiB | 16.00 |
| BMP | 54,988 KiB | 53.70 | 16,016 KiB | 15.64 |

两幅图像均为 16,000×12,000；使用 debug Viewer 和即时生成的自有 tmpfs 热源。原尺寸、平移、旋转、镜像每阶段比较 2,304 个精确像素，过期 worker 取消及回收通过。日志记录二进制、probe 和两幅源文件的 SHA-256。worker 每 5 ms 抽样，表中两列峰值仍不能相加作为同时进程树峰值；流程总耗时也不是首帧延迟。

这次新运行用于确认既有 BMP/PNM 路径及验收流程，运行间 RSS 波动不作为解码优化收益。它沿用现有 patch 采样；第 11 节对新格式另要求完整输出 core 的逐像素对照。所有 TIFF/JPEG 性能数值继续保持设计目标状态。

## 3. 四种技术解决的是不同问题

| 技术 | 减少什么 | 首次成本 | 真实能力边界 | 本方案用途 |
| --- | --- | --- | --- | --- |
| 源格式随机访问 | 不相关数据的 I/O 与解码 | 元数据和所需压缩段 | tile/strip 粒度；不等于任意像素直接寻址 | tiled TIFF、合格 strip TIFF |
| 缩放解码 | IDCT、输出与后续缩放的工作/内存 | 通常仍需顺序处理压缩流 | 不会消除 JPEG 熵前缀或 progressive 系数缓冲 | JPEG 快速预览 |
| 分块缓存 | 重复读取、重复解码、重复转换 | 第一次 miss 仍有源解码成本 | 缓存命中随机访问不等于源文件随机访问 | 平移回访、共享 native blocks |
| 图像金字塔 | 低倍率下处理过多原图像素 | 原生层无需新建；自建需完整处理数据并写盘 | 下采样层不能充当原尺寸像素 | 全图导航、跨倍率连续浏览 |

具体分类如下，调度器必须保存该分类，不能只提供一个 `supports_region: bool`：

| 输入 | 访问类别 | 首次局部读取 | 首次完整 fit 预览 |
| --- | --- | --- | --- |
| 当前 BMP/PNM | `DirectRows` | 选定行区间 | 当前为稀疏取样，不等价于精确抗混叠缩小 |
| tiled TIFF，无 pyramid | `IndependentBlocks` | 相交 tiles 及必要邻域 | 高质量全图缩略仍需处理整幅相关数据 |
| 多 strip TIFF | `IndependentStrips` | 相交 strips，通常包含整幅宽度 | 取决于所有相关 strips 的解码成本 |
| 单个超大压缩 strip | `SequentialOrOversizedBlock` | 小 ROI 不保证小内存 | 受 codec、构建及转换预算限制 |
| 经验证的 pyramidal TIFF | `NativePyramid` + block access | 选择合适层和块 | 优先低分辨率层 |
| 普通 baseline JPEG | `SequentialPrefix` | 从头推进；crop/skip 减少部分处理 | reduced IDCT，仍消费源流 |
| progressive / 多 scan JPEG | `FullCoefficient` | 常规实现先建立全图系数 | 缩小输出不解除系数内存要求 |
| 已物化的无损 tiles/pyramid | `MaterializedBlocks` | 直接读已完成缓存块 | 直接读已完成低分辨率层 |

依据为 libtiff 的 tile/strip API、libjpeg-turbo partial-decode API 与 libvips 的文件访问说明。[T1][T2][J1][V1]

## 4. TIFF / BigTIFF 路径

### 4.1 首期采用 libtiff 低层适配器

使用 `TIFFClientOpenExt`，由 C shim 提供 read/seek/size/close 回调。read 实现为继承源 FD 上的 `pread`，每个 decoder 保存独立逻辑 cursor；size 使用过滤前已验证的长度。禁止 worker 按路径重新打开源文件。`dup` / `File::try_clone()` 共享 open-file-description 的当前位置，不能当作独立 seek 游标。[T3]

首期用 `m` 选项及拒绝 map 的回调关闭源文件 mmap，使读取与地址空间账本可观察。元数据读取额度、单次/累计内存选项和每 handle 错误回调都在 `TIFFClientOpenExt` 前配置，首个 IFD 的解析也受限，不能等 open 完成后才开始计费。

每次请求按以下步骤执行：

1. 在隔离进程内检查布局、压缩方式、样本格式、尺寸、选定页和 level，返回有界能力描述。
2. 把逻辑 ROI 映射为编码坐标；加入显示滤波邻域，再找相交 native tiles/strips。
3. 检查 `offset + bytecount`、decoded length、plane 数、tile/strip 数及整数转换；在分配前预留整个任务的额度。
4. 用 `TIFFReadEncodedTile` / `TIFFReadEncodedStrip` 解压所需单元；处理 planar、字节序与有效边缘，再转换为明确布局。
5. 颜色转换、重采样、裁出 display cells；回报实际读取块、字节数、精确覆盖范围与状态。

低层返回值不是通用 RGBA。`BitsPerSample`、`SampleFormat`、`SamplesPerPixel`、`PlanarConfiguration`、`PhotometricInterpretation`、`ExtraSamples`、`Predictor` 等必须进入能力判定。PlanarSeparate 的一个 chunk 只是一个平面，不得把缺少的平面补零后报告成功。[T1][T6]

`TIFFReadRGBAImage*` 不作为大图核心：它会采用 8-bit packed display 表示，无法承担 16-bit 原样本验收，其方向和色彩行为也不能替代 JWM 的完整转换契约。[T7]

### 4.2 元数据与寻址也要有预算

BigTIFF 提供 64-bit offset/count；它本身不意味着 tiled、pyramidal 或低内存。首期仍保留 JWM 65,536 单轴上限；在该范围内增加 **文件偏移大于 4 GiB** 的验收，不顺便宣称支持任意巨型维度。[T4]

所有 offset/count 使用 checked `u64`；转换为 `usize`、`off_t`、`tmsize_t` 前检查目标范围，调用 tile/strip 索引 API 前检查其 `u32` 索引边界。用 `TIFFGetStrileOffsetWithErr` / `TIFFGetStrileByteCountWithErr` 记录真实寻址；优先 `O` 模式按需获取 strile 表项，`D` 仅延迟整表加载，不能替代 `O`。[T5]

建议初始可配置限制：单次 probe 元数据读取 8 MiB、单个 ICC 4 MiB、遍历节点 4096、深度 16、每批页描述 128 项；超出时返回 `MetadataBudgetExceeded` 或分页游标，而不是分配无限数组。未知标签应按长度跳过；未识别 tag 不等于必须失败，但影响样本解释的字段不允许猜测。数值是设计预算，仍需真实文件集校准。

### 4.3 strip 的退化情况

默认按独立 strip 定位，再按整条宽度估算成本。单条 decoded bytes 超过 32 MiB 时不接受普通 `Region` 计划。可返回 `NeedsSequentialPreparation` 或 `ResourceLimit`，具体依赖解码器能力。[T2]

不能把“所有压缩 strip 都必须完整驻留”当成格式定理：特定 codec/build 可以顺序输出 scanlines。但只有在固定版本、布局、codec 的峰值内存和读取日志证明有界后，才启用 `ScanlineSequential`；它仍不能在压缩 strip 内随意跳行。未压缩单 strip 的 strip chopping / 经验证的直接行读取是独立例外。[T3][T8]

### 4.4 JPEG-in-TIFF

Compression=7 与旧 OJPEG（Compression=6）分别列能力。前者的段可能依赖全局 `JPEGTables`；不能把 raw tile 字节一律当作独立 `.jpg` 喂给另一套 decoder。首期由 libtiff 处理表与封装，不另造不完整 JPEG 拼接器。[T9]

若使用 `JPEGCOLORMODE_RGB`，设置后重新查询样本布局和容量；YCbCr subsampling/positioning 及边缘单元需专项验证。JPEG-in-TIFF 的真实像素是**该文件的规范解码结果**，不要求等于有损压缩前图像。每段 reduced IDCT 是后续优化实验，不假定 libtiff 任意 tile API 自动支持缩放。[T10]

### 4.5 原生金字塔与多页

模型固定为 `Document → Page → ResolutionLevel`。主 IFD 链不等于金字塔；SubIFD 也可能含其他关联图像。用文件版本、IFD offset、父页关系作为稳定身份；遍历有 visited 集、深度和节点上限。主链选择与 SubIFD 选择分别使用对应 API，避免用变化的目录序号充当唯一身份。[T11]

仅对明确归属同一页、方向一致、样本/色彩可解释、下采样几何可验证的层提供 `NativePyramid`。没有可靠归属证据的主链小图仍是独立页/关联预览。对非二次幂层保存精确宽高与双轴比例，不能强制塞入现有 `step = 2^n`。

无原生低层时，可以先提供标记为 `ApproximateOverview` 的有界稀疏导航图，再逐步构建完整 filtered overview。该状态不得计入高质量 overview 完成率，也不得用于真实像素导出。

## 5. JPEG 路径

### 5.1 复用现有 shim，新增受限 FD 输入

新增大图专用入口，保留原 `reduced_jpeg(&[u8], …)` 及其小图预算。新增 source manager 只持有固定 FD、私有 offset、已知长度、有界输入缓冲、取消令牌和 I/O 计数。每次 fill 检查剩余输入预算和 deadline；EOF 不伪造为成功 EOI。C 错误跳转留在 C 帧内，Rust 回调不得 panic，也不得跨 Rust frame 执行 `longjmp`。

首期准入：8-bit、Huffman、单 scan、灰度/RGB/常规 YCbCr；实际检测到多 scan、progressive、其他颜色或精度时重做计划。不能让 `Unsupported` 在大图入口自动触发现有全图 Rust fallback。

保持现有 shim 的严格策略：缺 DHT 不接受隐式 MJPEG 默认表，解码警告按错误处理，确认真实 EOI 和既定尾随字节政策。header 中的 `jpeg_has_multiple_scans` 不能独自证明后续没有额外 SOS；流式状态机须验证到结束。如果沿用独立的 marker 预扫描，它是额外一次输入读取，必须单列 bytes/pass。

预览首期沿用 1、1/2、1/4、1/8 IDCT 比例，按方向映射后的目标尺寸选择不低于需求的最粗比例，再用有界行滤波生成不超过 1024 边长的导航图。16,000×12,000 在 1/8 下仍是 2000×1500；不能把它说成直接得到 1024 边长。可避免完整存放这张中间图，但其所有输出行仍要经过滤波。

### 5.2 一次扫描服务多个显示图块

现有每 cell 一个进程适合直接寻址 BMP/PNM；照搬到 JPEG 会重复熵前缀。一个 1080p 视口最坏跨 20 个 512 cells，逐块从头解码可能把相同前缀重做许多遍。

新 planner 将同一 source/page/recipe/generation 的缺失 cells 映射到**编码坐标**，合并为一个覆盖区域或按 y 排序的条带。一个 decoder 顺序推进，同时向多个输出 cells 分发样本。`jpeg_crop_scanline` 的横向范围要在首次 read/skip 前确定，不能在扫到中途后任意扩大。[J1]

调度契约：

- 同一 source revision 至多一个前台 JPEG scan；相同计划合并，后台构建让位于交互。
- 在目标批次输出预算内，同一 `(source, generation, scale, intent)` 的单个 batch 至多一个熵解码 pass；preview 与 exact 通常各需一个 pass，不能把两者合称一次。超大视口分批时明确记录 `scan_count`，不能假装没有前缀重放。
- 第一阶段保留一次请求、一次最终密封回包。多 cell batch 协议改造后，4K 典型可见集合可合并；不必先实现持久 worker。
- 以后若引入长会话，仅在 crop 范围相容、所需 y 尚未扫过时复用；向上平移、扩大横向范围或切换 scale 可能需要重启。
- `jpeg_skip_scanlines` 不支持 suspending source。取消通过输入/进度/条带边界和父进程终止实现，不能靠“暂时返回无数据”暂停该 API。[J1]

普通 JPEG 的 crop/skip 仍需处理顺序熵状态。文档和遥测必须报告 `SequentialPrefix`；restart markers 若没有可信偏移索引及受限格式支持，并不构成通用二维随机访问。OpenSlide Hamamatsu 是特定索引格式的例子，仍需建立/验证 marker 偏移。[J2][O1]

### 5.3 codec 护边与显示 halo 分开

最保守的 exact 路径是**全宽 scanline 解码后裁出 ROI**：只保留少量行及目标 cells，不存全图 RGBA，避免人为制造左右色度边缘。

优化 crop 路径先在目标 scale 的 ROI 外增加 codec 护边，再由 API 对齐到 iMCU；读取实际返回的 x/width，最后裁出 core。针对首期采样组合，可从左右各一个 scaled iMCU 护边开始实验，上下同时考虑 skip 的上下文。它是待验证策略，不能预先保证所有采样、平滑模式和库版本都精确相等。

libjpeg-turbo 官方特别指出，fancy 4:2:0/4:2:2 的 partial-width 边缘可能与全宽解码不同。[J1] 因此只对逐像素等价已通过的 profile 开启 crop 优化；失败时回到全宽行路径。显示双线性 1-sample halo、降采样滤波支撑域和 JPEG codec 护边是三笔不同的邻域成本。

### 5.4 完整性不能被提前 abort 掩盖

ROI 解码后 `abort` 只说明已处理区域可用，没有验证尾部、后续 scan 和 EOI。首期 exact batch 完成必须走完严格结束检查，再交给父进程密封和发布。它可能需要消费 ROI 之后的源数据，这一成本计入 `T_exact`，不能遗漏。

尤其不能用“`jpeg_skip_scanlines` 一次跳到底，再 `jpeg_finish_decompress`”证明完整性：3.2.1 的 skip-to-end 快捷分支会直接设置 `eoi_reached`。[J2] 严格路径通过真实 `read_scanlines` 解码并丢弃剩余输出，再 finish；source/marker 检查同时确认真实 EOI、单 scan 约束以及既定尾随字节政策。截断恰好落在 ROI 后、虚假 EOI 状态和后续意外 SOS 必须作为负向 fixture。

后续若增加提前呈现，回包必须分别包含 `RegionValidity` 与 `SourceIntegrity`。`Provisional/Pending` 可用于预览，不可转成 `Complete` 或发布完整持久 manifest。检测到截断、格式改变或源版本改变后撤销该 generation；不得把填黑、旧图或低层上采样统计为原尺寸完成。

### 5.5 渐进式 / 多 scan 的独立内存政策

普通 libjpeg 解码多 scan 时需要全图量级的 DCT 系数；输出缩小并不同比缩小该缓冲。其内存下限按实际 component block 网格计算：

```text
coefficient_bytes = Σc padded_blocks_x(c) × padded_blocks_y(c)
                        × 64 × sizeof(JCOEF)
```

网格包含采样因子的 block 对齐。常见 16-bit `JCOEF`、4:2:0 的估算约为每源像素 3 bytes，4:4:4 约 6 bytes；再加行缓冲、元数据、allocator、输出等，不能只用这个数设置进程上限。[J3]

对 192 MP，系数本身约 **549.32 MiB / 1098.63 MiB**，超过现有 256 MiB Region 地址空间。默认路径必须在 `start_decompress` 前尽量完成预检，并以分配器/进程限额兜底。现有扫描次数策略（36）应继续作为保守起点；拒绝合法但超限文件时说明限制，不称为数据损坏。

三种选择的决策：

| 方案 | 决定 | 原因及放行条件 |
| --- | --- | --- |
| 默认受限模式 | 超预算返回 `CoefficientBudgetExceeded`；可显示经标记的嵌入预览 | 可维护现有低内存约束；嵌入预览不能保证与主图完全一致 |
| 单独的大预算 worker | 后续可选模式，先给出内存/时间估算再执行 | 例如 4:4:4 192 MP 不能只预留 1 GiB；基于精确估算及余量逐任务准入，不改变普通 Region 上限 |
| 磁盘系数后端 | 研究项，未列为首期交付承诺 | 默认 `jmemnobs` 不自动提供可用磁盘后备；需要受限 FD、系数窗口管理和独立生命周期验收 |

转成金字塔仍要支付**第一次** progressive 解码的系数成本。libvips 或 tile cache 不能自动消除这个前置条件。[V1][V2]

## 6. 统一接口：描述能力，先规划再分配

以下是接口契约示意，不是已编译 API；实现时固定 wire schema 和所有整数范围。

```mermaid
flowchart TD
    V["视口与像素意图"] --> P["能力规划与预算预留"]
    I["隔离 probe 与来源身份"] --> P
    P --> C{"有效缓存命中"}
    C -->|是| R["已验证像素"]
    C -->|否| A{"实际访问能力"}
    A --> T["TIFF 独立块读取"]
    A --> J["JPEG 合并顺序扫描"]
    T --> W["受限 worker 与密封回包"]
    J --> W
    W --> Q["身份、覆盖、质量校验"]
    Q --> R
    R --> D["Cairo 合成与呈现"]
```

```rust
enum AccessKind {
    DirectRows,
    IndependentBlocks { block_w: u32, block_h: u32 },
    IndependentStrips { rows: u32 },
    SequentialPrefix,
    FullCoefficient,
    MaterializedBlocks,
}

struct RasterSourceInfo {
    source: SourceId,              // pinned identity + FileVersion
    pages: BoundedPageList,        // stable page IDs, lazy enumeration
    capabilities: DecodeCaps,      // layout/codec/sample/colour combinations
    backend: DecoderFingerprint,
}

struct LevelInfo {
    page: PageId,
    level: LevelId,
    encoded_size: SizeU32,
    to_level0: RationalTransform,  // independent x/y ratios, pixel phase
    access: AccessKind,
    origin: LevelOrigin,          // source-native / generated / embedded preview
}

struct RegionRequest {
    source: SourceId,
    page: PageId,
    generation: u64,
    request_id: u64,
    logical_rect: RectU64,         // oriented level-0 grid, half-open bounds
    target_scale: RationalScale,
    intent: PixelIntent,           // ExactLevel0 / Preview / Export
    recipe: RecipeId,             // colour, alpha, filter, decode policy
    budget: BudgetLease,
}

struct DecodePlan {
    identity: RequestIdentity,     // source/page/generation/request/recipe/intent
    lease: BudgetLeaseId,          // immutable reservation + deadline
    plan_hash: PlanHash,           // binds work list and output contract
    level: LevelId,
    encoded_regions: BoundedRegions,
    native_units: BoundedWorkList,
    output_cells: BoundedCells,
    cost: CostEstimate,            // input, blocks, scratch, output, CPU class
    fallback: Option<FallbackReason>, // never an implicit full raster
}

trait RasterDecoder {
    fn inspect(&mut self, budget: &Budget) -> Result<RasterSourceInfo>;
    fn plan(&self, request: &RegionRequest) -> Result<DecodePlan>;
    fn decode(&mut self, plan: &DecodePlan,
              sink: &mut BoundedSink, cancel: &Cancel) -> Result<DecodeReceipt>;
}
```

`DecodeReceipt` 至少含 source/page/level/recipe/generation/request ID、plan hash、lease ID、实际 decoded rect、core rect、layout、stride、byte length、质量来源、coverage、源完整性状态和统计。decoder 验证 plan 的身份与当前固定源一致，父进程对照原 request/plan 复算维度与长度，确认父子预算一致；不信任 worker 自报 `success`。完成必须同时满足：版本有效、回包完整、期望覆盖齐全、质量符合 intent。

错误使用类型化集合：`Cancelled`、`StaleSource`、`UnsupportedLayout`、`UnsupportedCodec`、`ResourceLimit`、`DeadlineExceeded`、`CorruptInput`、`CacheMiss`、`IncompleteSource`。单块损坏可以保留其他已验证区域并显示局部错误，不能把缺块当透明真值；是否允许稀疏透明块由明确格式规则决定。

### 6.1 坐标与精度契约

| 坐标空间 | 定义 | 规则 |
| --- | --- | --- |
| encoded/storage | 文件实际样本排列、TIFF block 网格、JPEG 扫描方向 | decoder 与缓存 L0 的基准 |
| logical level-0 | 应用文件方向元数据后的原图坐标 | UI 裁剪和原尺寸像素索引使用；方向只应用一次 |
| selected level | 指定 pyramid/IDCT 层的网格 | 保存真实比例和像素相位，外扩 ROI 用 floor/ceil 覆盖 |
| viewport/backing | 用户旋转/镜像/pan/zoom、窗口和 backing scale | 先逆变换得到 logical ROI，再映射到 storage |

矩形均为半开区间，运算先 checked 整数再有限精度变换；像素中心约定显式记录。1:1 指一个 logical 源样本对应一个 backing 像素，而不是一个逻辑窗口点。`ExactLevel0` 和 export 禁止读取低层后放大；文件原生 pyramid 低层也不例外。

### 6.2 显示质量与原样本分层

无损 TIFF 原样本检查保留 u8/u16；display surface 复用现有 sRGB 与 Cairo premultiplied 约定。高位深降为 8-bit 是显示转换，不是丢弃原样本后宣称保真。float/多光谱首期可明确 Unsupported，后续增加 tone mapping/channel mapping 时必须给出 recipe。

ICC hash、输出色彩空间、rendering intent、alpha 是否关联、量化规则、IDCT/upsampling、resampler 及版本进入 recipe。UI 旋转/pan 不应制造一套重复源缓存。CMYK 无有效配置文件、未知 photometric、异常 alpha 不猜测成普通 RGB。

## 7. worker 协议与资源隔离演进

当前 worker 在安装过滤器前获取长度，随后关闭 FD 3 及以上并限制路径 open、socket、clone、descriptor acquisition 等；过滤后 `fstat` 也不可用。新增 decoder 不能依靠这些 syscall “碰巧可调用”。[R3]

分两步迁移：

1. **单次区域 adapter**：TIFF 使用现有生命周期和 output cap；BMP/PNM 无行为变化。单块输出继续不超过 1024×1024 RGBA。
2. **有界 batch / builder**：单独版本化协议。batch 声明 cell count、每 cell 的尺寸/layout/offset、总长和总预算；退出后父进程密封整个结果，再校验和发布。建议 batch 输出上限 64 MiB，单 cell 仍有独立上限。只扩大这一种 purpose 的 `RLIMIT_FSIZE`，不放宽普通回包验证。

64 MiB 的一次 batch 可容纳 4K 典型最坏 54 个 514×514 RGBA cells；8K 视口或大预取环必须减少覆盖、选择较粗预览或分批，并显示相应状态。worker 可以逐块写 memfd，不能先在堆上再做一份同样大的完整 batch。

多个 cells 引用同一个 batch 映射时，按 backing object 计费并持续保留其全部额度，直到最后一个引用释放；淘汰一个 cell 不代表对应 memfd 空间已经归还。若拆分/复制为独立 cell backing 以改善淘汰粒度，复制期间的瞬时双份内存也必须预留。

builder 所需的临时存储由可信父进程在私有缓存目录创建，再通过**明确列出的固定 FD 槽位**继承。必须同步修改 `close_range` 策略、FD 验证、输出长度和总写入额度；不开放任意 pathname write。缓存压缩/解析若引入额外不可信编码，同样放在隔离边界内。

任何增量流式回包都需要新的只读发布/密封机制，不能让 Cairo 映射仍可被 worker 修改的页面。首期保留退出后发布，可减少这项改造风险。

取消按 source 与 generation 管理。前台收到新 generation 即停止接纳旧结果；worker 能合作取消时尽快退出，否则父进程终止并回收。不可中断的内核 I/O 仍可能延迟回收，资源槽保留到实际 reap；取消 UI 完成与子进程已回收分开记录。

## 8. 缓存与图像金字塔

### 8.1 两级内存缓存

| 层 | 内容 | 价值 | 淘汰方式 |
| --- | --- | --- | --- |
| native block cache | TIFF 原生块/plane 或规范 JPEG L0 样本 | 相邻 display cells 不重复解码同一块 | byte-budget LRU，正在使用的对象计入 pinned bytes |
| display cell cache | 当前色彩/scale/filter 的 Cairo-ready cells | 平移命中后直接合成 | 可见优先、按访问更新、余量内预取 |

P0/P1 的 native block 复用先限于**同一个批次内部**，跨请求只有 display cache。P3 若增加跨 worker 的 native cache，必须扩展类型化 `NativeBlock` 回包，保存位深、平面、stride、有效区域、长度/散列与 recipe；父进程验证并密封后，下一次 worker 通过预先授权的只读 FD 槽位消费。该能力依赖第 7 节协议及 FD 白名单改造，不能假定一次性 worker 自动保留 native 样本。P1 的 u16 量化前验收由 codec 测试接口输出有界原样本记录，不以 8-bit display 回包代替；生产跨 worker 复用另行放行。

两者不能各自认为自己拥有全部内存预算。文件切换撤销旧工作；旧缓存仅在全局额度内保留。按运动方向预测少量下一块，反向移动立即调整；高代价 JPEG 不因鼠标每次移动都创建新进程。

缓存键至少包含 `FileVersion + page/IFD + level + rect/native-unit + sample-layout + recipe + decoder-fingerprint + cache-schema`。原始 source 数据和显示变换不要混为一个键。变更 ICC、升级 codec 或修复坐标舍入后相应缓存失效。

### 8.2 私有持久缓存

沿用现有 `RasterCache` 的私有权限、校验和原子发布原则，建立独立的 `TileStore v1`，保留原小图缓存额度。基线格式采用有界 raw 样本块加校验，避免为 exact L0 再次 JPEG 编码。可选无损压缩在额外基准后启用；不得按假设压缩比承诺磁盘空间。

默认先做有限的会话内缓存；持久大图准备沿现有磁盘缓存的显式启用策略。建议用户启用后的初始磁盘额度为单源 2 GiB、总计 4 GiB，并留出可配置的剩余空间下限。容量不足时保留已验证部分并停止构建，不阻塞基本查看、不静默无限增长。

发布协议：私有 staging → 逐块长度/散列校验 → 原子发布块 → 原子发布 manifest。manifest 记录 `partial/complete`、完整层集合、coverage、来源版本、构建配方、源散列（若已完整计算）。崩溃时只有验证过且已提交的块可复用；不存在“目录存在即已完成”的判断。

对于尚未完成严格源验证的 JPEG，已写块仍携带 `SourceIntegrity::Pending`，不能仅因块校验和正确就在重启后升级为 exact。尾部验证失败时撤销这一代；完整验证通过后才原子提升对应 manifest 的完整性状态。

`FileVersion` 检测与内容不可变保证分开：会话内继续做 FD/path 前后校验；持久缓存记录完整 source digest 作为来源证据。普通快速重用若只比较版本元数据，必须如实定义其保证；要求内容级确认时重新散列或使用已验证的不可变快照，不把首尾取样 hash 冒充完整内容 hash。源版本变化立即作废整代缓存。

### 8.3 一次扫描构建多个层

baseline JPEG 用一次全宽顺序 pass 产出 L0 tiles，同时以有限行窗口生成 lower levels。不要为每个 level 重新从 JPEG 文件头解码。对 TIFF 可直接使用原生层；缺失层才按块/条带生成。

持久层不必存显示 halo：相邻已验证 core 可在读取时拼出 halo，边缘只存有效尺寸，减少固定 padding 浪费。JPEG 的 codec 护边在源解码阶段处理，不能靠缓存拼接弥补错误色度边界。

generated pyramid 的像素总量近似 `N × (1 + 1/4 + 1/16 + …) = 4N/3`。对 192 MP RGBA8，紧凑未压缩 payload 约 **976.56 MiB**，其中新增低层约 **244.14 MiB**；有限层、整数舍入、边缘 padding、索引和校验使实际用量不同。高位深按 bytes-per-sample 另算。

必须写明生成滤波器、色彩空间、alpha 和边界规则。推荐生成层在适当的线性光、预乘 alpha 工作空间做区域平均/有限支撑低通，再按固定规则存储；与现有 BMP/PNM 的稀疏点采样区分。native overview 由外部软件生成时不能宣称它等于 JWM 的生成配方。[V3]

## 9. 依赖选型与发布要求

以下是 2026-12-02 核查快照，不是永久“最新版”断言。实现时重新固定版本和构建产物。

| 候选 | 选择 | 主要理由 / 需要补足 |
| --- | --- | --- |
| libtiff 4.7.2 或经验证含对应修复的发行版构建 | TIFF 主 adapter | tile/strip、BigTIFF、复杂 TIFF 生态；需窄 C shim、内存额度和 codec 白名单 |
| 仓库已锁定 `tiff 0.11.3` | 合格子集候选及独立参考 | 有 chunk API，并非只能整图；planar/subsampled、SubIFD 解码必须按能力证明 |
| libjpeg-turbo 3.2.1 或包含相关 partial-decode 修复的构建 | JPEG 主 adapter | 复用已有 C bridge；新增 streaming/crop/skip/batch，不再平行引入另一套大 JPEG API |
| 已有 `image 0.25.10` / `zune-jpeg 0.5.15` | 有界兼容与交叉参考 | 保留既有小图回退；不能从 `Read+Seek` 类型推断内部无整图缓冲 |
| `turbojpeg` Rust wrapper | 首期不新增 | 安全包装和底层 API 的 crop/streaming 覆盖不同；已有 shim 更贴合固定 FD 与错误边界 |
| 已有 `moxcms 0.8.1` | 继续共享色彩转换 | 高位深 TIFF、alpha、CMYK 等新增组合单列验收 |
| libvips | 同机对照、可选离线转换 helper | demand-driven/pyramid 工程成熟，但普通 JPEG 随机访问仍需物化；不要绕开 JWM 资源与身份模型 |
| OpenSlide | 特定 whole-slide 格式的后续插件 | 适用于其已支持格式，不作为通用 TIFF/JPEG 的必要依赖 |
| GPU/nvJPEG 等 | 后续实验 | 当前 Cairo 路径、冷启动、host/device 拷贝、设备支持与像素差异未证实收益，首期无此依赖 |

libjpeg-turbo 3.2.1 release notes 包含特殊 partial crop 越界及 `skip_scanlines` 跳行错误修复；libtiff 4.7.2 包含多项布局、分配及 `O` 模式修复。新区域路径不能仅因系统导出了所需符号就放行。[J4][T12] libtiff 的滚动文档中出现未来版本行为，也不能作为该版本已发布的证据。

构建时记录 `pkg-config` 实际版本、库文件/构建标识、静态/动态链接、CPU SIMD、启用 codecs 和运行时 fingerprint；`Cargo.lock` 不能锁定系统 C 库。CI 对计划支持的发行版矩阵做 capability probe。缺少合格库时关闭对应大图能力，保留已有有界路径并给出原因。

libtiff 按 LibTIFF license 分发；libjpeg-turbo 包含 IJG/BSD 类许可条件，不能用 Rust wrapper 的许可覆盖 C 库。若加入 libvips/OpenSlide，单独核对其 LGPL 分发要求与依赖清单。发布包保存实际启用依赖的许可和来源，不把整条 codec 链统称 MIT。[T13][J5]

## 10. 内存、I/O 和时间预算

**本节所有新增数值都是设计预算或算术推导，不是实测性能。** `MiB = 2^20 bytes`，192 MP 指 192,000,000 像素，不是 192 Mi 像素。

### 10.1 先算出无法回避的 payload

| 项目 | 计算结果 |
| --- | ---: |
| 16,000×12,000 RGB8 全图 | 549.32 MiB |
| 同尺寸 RGBA8 全图 | 732.42 MiB |
| JPEG 1/8 输出 RGBA8，2000×1500 | 11.44 MiB |
| 512×512 RGBA8 core | 1.00 MiB |
| 514×514 RGBA8，包含双侧一像素 halo | 1.00783 MiB |
| 48 个上述 cells | 48.38 MiB，另加 overview / surface / runtime |
| 512×512 RGBA16 core | 2.00 MiB |
| 全宽 16,000×512 RGBA8 拼装带 | 31.25 MiB，tile 对齐/附加缓冲另算 |

无旋转且 source scale=1 的任意对齐视口，每轴最多 `ceil((extent - 1)/512) + 1` 个 cells：

| backing viewport | 可见 cells 最坏值 | 加完整一圈预取 | 决策 |
| --- | ---: | ---: | --- |
| 1920×1080 | 5×4 = 20 | 7×6 = 42 | 现有 48-cell 额度可覆盖该几何情形 |
| 3840×2160 | 9×6 = 54 | 11×8 = 88 | 48-cell 模式不能保证全分辨率覆盖；先禁预取或提高专用 byte budget |
| 7680×4320 | 16×10 = 160 | 18×12 = 216 | 需要明确降级/分批；不承诺低内存下任意视口全部原尺寸 |

任意旋转、跨屏、多个视口和更宽滤波支撑域按实际逆变换重算，不能直接套表。HiDPI 必须使用 backing 尺寸。

### 10.2 初始 profile 与联合账本

| 项目 | 建议初值 | 约束含义 |
| --- | ---: | --- |
| 兼容低内存 display cells | 不超过现有 48 cells / 文档 51 MiB envelope | 保持 BMP/PNM 行为及超限状态提示 |
| 标准 4K display cache | 96 MiB | 包含所有已缓存/被引用的 display payload；按 bytes 收费 |
| 可选 native block cache | 32 MiB | 与显示缓存、当前任务联合准入；不得隐性重复计费额度 |
| overview 输出 | 1024 最大边，至多 4 MiB RGBA | preview 和 exact 状态不同 |
| 单 native strile 解码 payload | 32 MiB | 更大单元转为另一种计划或拒绝 |
| libtiff 内部累计申请额度 | 64 MiB，单申请 32 MiB | 只约束该 handle 的内部申请，不等于总 RSS |
| 普通 Region worker | 256 MiB AS、2 s CPU、3 s wall | 首期保持现值；库/运行时映射也占 AS |
| 新 JPEG scan/builder profile | 先采用 256 MiB AS；8 s CPU、12 s wall 的候选上限 | 明确新 purpose；超时失败，不自动放大；是否足够由矩阵验证 |
| 在途 batch 输出 | 每任务 64 MiB；总计 128 MiB | memfd 页面也进入总资源账本 |
| 交互 decoder 并发 | 最多 2；同源 JPEG scan 最多 1 | 高代价任务执行时暂停后台；还须通过 byte credits |
| 标准 4K Viewer RSS | 目标 ≤256 MiB | 包含 Cairo/softbuffer、缓存、overview、运行时，不是只算 tiles |
| 单 worker RSS | 目标 ≤160 MiB，AS 硬限如上 | 测量后按版本/codec 拆分；不能用 AS 代替 RSS |
| 独立 Viewer 进程树内存 | 标准场景目标 ≤768 MiB | 同时测所有 worker 与共享 memfd；多 Viewer 另做总量策略 |

推荐使用 `reserved_native + decoder_scratch + conversion + output + cached + pinned + presentation + margin` 的联合预算。额度授予在分配之前；执行中按实际消耗回补。独立的最大值不能被所有并发任务同时无条件占满。libtiff 内部限额不覆盖调用方缓冲或所有外部 codec 分配；进程限制仍是最后防线。[T14]

P0 实现切片：共享图像库的 `region_credit::ByteBudget` 已提供整项原子预留、分离输出额度、所有权释放和并发上限回归。Viewer 尚未接入该账本；worker、图块缓存和显示内存仍需分别接线并通过真实像素及资源验收。此切片不改变已发布的图像限制，也未启用 TIFF/JPEG 区域解码。

128 MiB batch 存在额度不意味着立即分配全部。4K 双份 RGBA backing surface 本身约 63.28 MiB；再加 96 MiB display cache 后，256 MiB parent 目标中的余量必须留给 native cache、runtime 和转换。压测未闭合前，不开启全部预取额度。

I/O 预算独立于内存：初始 batch/scan 读取最多 512 MiB、单输入缓存至多 1 MiB；这是累计 read bytes，重复读取也收费。超大 BigTIFF 可以只读远端小块，因此不把文件长度直接当读取额度。需要更长顺序转换时采用单独的、有累计 CPU/I/O/写盘上限的 preparation job，不循环创建短任务以绕过总限额。

单源长任务的许可、预计写盘量与完成状态可在 Viewer 中明确呈现；本设计没有让后台无限预计算的默认行为。profile 中持续 session 若被引入，CPU `RLIMIT` 是进程累计值，不能把每请求 8 s 误当成每次自动重置。

### 10.3 目标延迟与测量条件

参考验收场景：192 MP、release 构建、固定 6 个性能核、本地 SSD、1080p/4K backing、先关闭后台预取；记录具体 CPU、频率策略、文件系统、codec build、Cairo backend。下表是待校准目标，不外推至任意压缩率、存储或机器。

| 指标 | 初始目标 | 必须单列的退化情况 |
| --- | --- | --- |
| metadata / 首次计划，热源 P95 | ≤50 ms | 深 IFD 链、缺失 metadata、文件头很大 |
| 原生金字塔首个可用 overview，热源 P95 | ≤200 ms | 无原生层不适用该门槛 |
| baseline JPEG scaled preview，热源 / 冷源 P95 | ≤500 / 800 ms | 高熵输入、非首期格式、嵌入 preview 分别计数 |
| TIFF native ROI，热源 P95 | ≤100 ms | 条带 read amplification、大块、慢 codec |
| baseline JPEG 首次 exact viewport，热源 / 冷源 P95 | ≤1200 / 2000 ms | top/middle/bottom、完整性尾部验证、扫描次数分别报告 |
| 内存命中后完整可见帧 P95 | ≤33.3 ms | UI 线程处理目标 ≤4 ms，合成/呈现另量 |
| 磁盘 tile 命中后可见帧 P95 | ≤100 ms | 不将内存热命中混入统计 |
| 可合作取消 P95 / 强制终止到回收目标 | ≤50 / 250 ms | 不可中断 I/O 独立报告；不得虚报已 reap |
| 1 小时往返浏览 | 稳态 RSS 增长 ≤5%，无持续 worker/FD 增长 | 固定工作集；先区分缓存增长与泄漏 |

缺原生层 TIFF 的首次高质量 fit、完整 pyramid 构建不设伪造的统一毫秒保证：先报告 `source bytes/s`、`decoded MP/s`、完成时间与写盘量，再建立分 codec 门槛。所有目标需与基线同机 AB/ABBA 比较，达不到就保留未验收状态并调整方案。

## 11. 真实像素验收协议

### 11.1 四层证据必须同时成立

| 层 | 对照 | 通过条件 |
| --- | --- | --- |
| 原样本 / 规范解码 | TIFF lossless 与独立参考；JPEG 与固定配置全宽规范解码 | exact 路径 mismatch=0、max_abs_error=0；u16 在量化前比 |
| 区域、方向和图块拼接 | 同 recipe 的整图/全宽结果裁出相同 ROI | core 全像素相等；边缘/接缝单列，无缺行、重行、错位 |
| 颜色、alpha 和显示 | 固定 ICC/量化/预乘规则的参考 surface | 精确整数流程要求字节相同；跨 CMS 容差另列，不能掩盖几何错误 |
| 原生窗口与生命周期 | 私有 X11、Wayland 1×/2×，读取真实画面 | 1:1 来自 L0，状态和 coverage 正确；旧 generation 不能落屏 |

JPEG 的压缩前彩色 pattern 不能作 byte-exact oracle；先记录编码文件 hash，再由独立的全宽参考程序按固定 IDCT、upsampling、颜色配置生成规范像素。该程序与 adapter 共用 codec 时，仅证明区域规划/边缘/拼接正确，不代表独立证明 codec 本身无错；再用 zune/其他独立实现做差分审查，容差及差异原因独立记录。

缩放 IDCT 应对照**同一 scale 的规范解码**，不要求它等于“全尺寸解码再任意 resize”。native pyramid 按该层自身的真值验证；generated pyramid 按声明的滤波配方验证。EXIF 内嵌 thumbnail 永远不是 exact L0 oracle。

精确 cropped export 继续保留 16 Mi 像素上限和原子 PNG 发布；从 L0 读取，再应用用户旋转/镜像，不能从屏幕截图或低层缓存导出。16-bit 原样本保真能力与现有 8-bit 显示/导出能力分别报告，不暗示当前 PNG 导出已经支持全部高位深组合。

### 11.2 文件矩阵

所有大 fixture 使用确定性 seed 生成，记录 generator/encoder 版本、参数、SHA-256、layout tags；真实照片/扫描件另附可分发来源及许可。小尺寸完整像素矩阵作为每次提交门禁，大尺寸和 >4 GiB 寻址放入专项验收。

| 维度 | 必须覆盖的 case |
| --- | --- |
| TIFF 存储 | tiles 256/512/1024、非方形；strip rows=1/16/256/整图；Classic/BigTIFF；大小端；偏移 >4 GiB |
| TIFF 编码 | uncompressed、LZW、Deflate、PackBits；JPEG=7 单列；旧 OJPEG=6、未知 codec 检查明确拒绝/兼容状态 |
| TIFF 样本 | RGB/gray u8/u16、palette、planar/contig、associated/unassociated alpha、YCbCr；CMYK/float/多光谱按里程碑验收或拒绝 |
| TIFF 层级 | 主链多页、SubIFD 树/链、非二次幂缩略层、方向不同的层、坏归属、循环/超深 IFD |
| JPEG 编码 | 灰度/RGB/YCbCr 4:4:4、4:2:2、4:2:0；baseline、progressive、多 scan；有/无 restart；CMYK/YCCK、其他精度/算术编码明确分类 |
| JPEG 边界 | 奇数尺寸；iMCU−1/iMCU/iMCU+1；1 像素宽高；真实左右边缘；SIMD on/off；fancy/non-fancy；scale=1/2/4/8 |
| 几何与显示 | EXIF/TIFF 方向 1–8；用户旋转/镜像；缩放 0.37/0.75/1/1.25/2；HiDPI 1×/2×；1080p/4K/8K 配额状态 |
| 恶意或损坏 | 短读、截断、EOI 缺失、异常 scan 数、缺表、超大 tag/count、越界 offset、坏块、缺 plane、无效 ICC |
| 生命周期 | 快速翻页/平移、取消、worker 被停止/杀死、同名替换、原 FD 原位改写、删源、缓存损坏、磁盘满、重启和构建崩溃 |

P1 先放行常见 RGB/gray u8/u16、contig、无损 tile/合格 strip；P2 再放行 JPEG=7、planar/alpha/原生多层；不支持的组合要进入负向测试。仅库声称支持某格式，不足以把 JWM 的整行矩阵标记为通过。

### 11.3 ROI 与真实访问证据

除已有中央 48×48 像素 patch 外，增加完整 core 比较：每种格式/布局按固定 seed 选择至少 100 个 ROI，覆盖四角、中心、图块/strip/MCU 边界、非整 tile 尾部和全部方向。每个选中 ROI 比较所有像素，不只抽色块。

图案同时含坐标编码、tile ID、细字、单像素线、色度边缘、棋盘、高熵噪声和渐变；避免纯色或极低熵样本让压缩解码看起来异常快。接缝按边界两侧各不少于 8 个输出像素的带单列 hash/mismatch。

访问日志应能证明路径选择：

- 对 TIFF，记录实际 native unit IDs、plane、offset/length、unique/repeated read bytes。纯 metadata 之后，未请求且不属于滤波依赖的 tiles 不应被读解。
- 固定尺寸随机 ROI 的 TIFF 数据读取集合按块几何预测；远离原点不应像 JPEG 一样产生越来越长前缀。底层 read-ahead 的实际磁盘字节与逻辑回调字节分别记录。
- 对 JPEG，分别记录 prefix bytes、完整性尾部 bytes、scan restart count、输出像素和 IDCT 相关统计（若可获得）；不得只展示小输出缓冲就声称 O(ROI) 解码。
- 对缓存，分别记录 native/display/disk 命中与真正 source decode；清空 JWM cache 不代表 OS page cache 也冷。

定义 `decode_amplification = 实际解码样本数 / 有效请求样本数`；压缩输入 `read_bytes` 单列，不把压缩字节除以 RGBA 字节当作通用随机访问指标。native dependency proof、timing 和像素证据缺一不可。

### 11.4 安全、失败和恢复

保留现有固定 FD、regular file、FileVersion 和路径复核语义。当前 Viewer 并非全局拒绝源路径 symlink；文档不得声称已经有这种政策。缓存临时文件和发布位置另行要求私有目录、受控名称和防替换检查。

逐项故障注入：分配前超预算、读到一半取消、输出长度错、worker crash、未密封 memfd、错误 page/recipe/generation、源在 decode 前/中/后变化、builder 每个提交边界终止、磁盘满。期望没有旧像素误报成功、没有残留无限工作、没有 partial manifest 被当 complete、没有额外整图 fallback。

原尺寸和导出正确性失败时，性能分数无效；出现白块、透明占位、错误帧或超限未声明，不能以“最终进程退出码为 0”通过。

## 12. 基准记录与可复现交付

时间点使用单调时钟：安全打开、header ready、plan ready、首个 preview payload、首个实际 preview frame、exact payload、exact visible coverage 完成、最后一次呈现、取消请求、worker exit/reap。分别记录 source read、entropy/decode、ICC、resample、IPC/map、Cairo 合成及呈现；并行区间不可直接相加为端到端时间。

至少区分三种环境：

1. 新 Viewer 进程、JWM cache 为空、OS 源页缓存已热。
2. 新进程和应用冷缓存，尽力使专用测试源冷；`posix_fadvise` 仅是提示，无法证实真正冷读时标记 `cold_unverified`。不清理用户系统全局 page cache。
3. 同进程 native/display cache 命中，以及新进程 disk-cache 命中，分别测量。

fixture 生成、散列及 oracle 建立在计时区间外。热样本至少 100 次才报告 P99；冷样本至少 30 次报告 P50/P95，并附全部原始值和分位数方法。GPU 或真实显示器以后加入时，分别给出 backend/driver/显示拓扑；软件私有会话结果不代表硬件显示延迟。

内存至少记录 parent `VmHWM`、每个 child 退出时的 `wait4`/`ru_maxrss`、同一时刻进程树 RSS/PSS、缓存计费、memfd 大小、可用时的独立 cgroup `memory.peak`。RSS 相加可能重复计算共享页；cgroup 又包含部分文件页，必须注明口径。5 ms 抽样仅是辅助，不作精确峰值证明。

建议实现后的证据 schema（下面是**未运行的空模板**）：

```json
{
  "schema": "jwm.viewer.region-acceptance.v1",
  "status": "not_run",
  "source_commit": null,
  "binary_sha256": null,
  "fixture_sha256": null,
  "oracle": {"implementation": null, "recipe_hash": null},
  "environment": {"cpu": null, "backend": null, "cache_state": null},
  "request": {"page": null, "level": null, "roi": null, "intent": null},
  "actual_path": null,
  "source_integrity": null,
  "coverage": null,
  "pixels": {"compared": null, "mismatches": null, "max_abs_error": null},
  "io": {"read_bytes": null, "native_units": null, "scan_count": null},
  "timing_ms": {"first_preview_frame": null, "exact_visible_frame": null},
  "memory": {"parent_peak_kib": null, "child_exit_peaks_kib": null,
             "tree_peak_method": null, "tree_peak_bytes": null},
  "cancellation": {"requested": null, "reaped": null},
  "artifacts": []
}
```

在现有 `region_native.py` 上保留 BMP/PNM gate；新建格式 fixture/oracle、codec-only 和 native viewport 三层工具。未来命令/文件名在实现 PR 中确定，不在本方案中把尚不存在的脚本写成可运行成果。

CI 每次都发布小型 JSON、manifest、版本和 hashes；失败再附截图/详细日志。192 MP 大图由可复现 generator 构造，不提交数百 MiB fixture。源码改动按仓库 [CONTRIBUTING](../../CONTRIBUTING.md) 的实际 native / CI 门禁推进；任何 skip/环境失败单列，不能算成功。

## 13. 分阶段实施与退出标准

| 阶段 / 独立 PR | 主要改动 | 依赖 | 必须拿到的证据 |
| --- | --- | --- | --- |
| P0：能力与账本 | `RasterSourceInfo/Plan/Receipt`、DirectRows adapter、byte credits、阶段时间 | 当前区域实现 | BMP/PNM exact、取消/替换、RSS 和延迟同机不退化；新旧回包边界测试 |
| P1：TIFF 基础 | libtiff shim、tile/合格 strip、BigTIFF offset、常见 u8/u16 | P0、合格 C 库构建 | native units 读取证明、独立 lossless 像素、>4 GiB 偏移、超大 strip 拒绝、原生窗口 |
| P2a：TIFF 多层与色彩 | 页/level、SubIFD、planar/alpha/JPEG=7、ICC | P1 | 不串页、方向 1–8、边缘块/多 plane/色彩、level provenance |
| P2b：JPEG 预览与批处理 | FD source、缩放、全宽 exact、合并 batch、受限 scan profile | P0、batch 协议、合格 libjpeg-turbo | 192 MP baseline 全 core equality、每 scale/intent 一次批扫描、完整性/取消、top/middle/bottom 成本 |
| P3：缓存与金字塔 | byte LRU、TileStore、单 pass 多层、配额/原子 manifest | P1/P2b | 二次导航延迟、exact L0 无损、写盘上限、崩溃恢复、重启版本失效 |
| P4：扩大能力 | 大 progressive、受控系数后备、复杂 strip/特殊色彩 | 前述稳定证据 | 逐 profile 工作集、超限策略、故障恢复和像素矩阵；未通过保持关闭 |
| 实验分支 | restart-index、JPEG-in-TIFF reduced IDCT、GPU | 可对照的稳定 CPU 路径 | 收益超过初始化/拷贝/维护成本，且无像素与资源退步 |

P2a 与 P2b 可在 P0/P1 接口稳定后并行；先完成正确的全宽 JPEG 流式路径，再优化 crop。不要把 codec、缓存格式、持久会话和 renderer 更换捆在一个 PR。

建议修改位置：共享契约与格式适配器放入 `jwm_content_image`（或其独立子模块），Viewer 保留用户交互、Cairo surfaces 和任务编排；不得让共享解码核心依赖 Viewer。`worker.rs` 负责进程协议和准入，`tiles.rs` 负责 viewport 到计划与呈现，`crop.rs` 复用 exact intent。维护其他入口既有文件授权语义。

## 14. 主要风险与决策回退

| 风险 | 早期信号 | 回退 / 处置 |
| --- | --- | --- |
| JPEG 每 cell 重放前缀 | 同 generation/scale/intent 多次 header/start，bytes read 异常大 | 合并批次；不靠增加 worker 数掩盖 |
| crop 色度边缘差异 | seam mismatch、只在 SIMD/采样组合出现 | 禁用该 profile crop，回全宽 scanline |
| TIFF 元数据或大 strip 爆内存 | probe/单块 reservation 超限 | 分页 metadata、O 模式、拒绝或受限 preparation |
| 首次 fit 被误报很快 | overview 存在但质量/coverage 未知 | 区分 approximate/native/generated，报告首个完整 filtered frame |
| progressive 低分辨率仍 OOM | 系数估算已大于 Region 限额 | 提前拒绝，独立资源模式；不放大全局限制 |
| native/display/disk 三份缓存失控 | pinned/在途字节没有进入总账 | 统一 credits，取消预取，减少驻留层 |
| 过期源/页混合 | receipt 身份不一致、page key 只有序号 | 严格键与 generation 检查，撤销整个失效版本 |
| 缓存构建不可恢复 | partial 被读取为 complete、磁盘耗尽 | 分块原子提交、manifest 状态、可清理 staging 与 quota |
| C 库系统版本漂移 | crate 版本没变但像素/RSS 改变 | build/runtime fingerprint、版本门禁、缓存 recipe 升级 |

## 15. 本次结论与验收状态

本次已完成源码与上游资料核查、路线比较、统一接口和 worker 演进设计、预算计算、真实像素协议、依赖建议和 PR 拆分。**新增 TIFF/JPEG 大图性能、192 MP 渐进式支持、crop 护边等价性、缓存金字塔构建与新资源目标均未运行验收。** 这些项目必须按上述协议取得证据后，才能改为已实现/已通过。

推荐首先交付 **P0 + P1 TIFF 基础**，并同步准备 JPEG 规范全宽 oracle。它最直接复用已有区域渲染，又能形成与 JPEG 顺序成本对照的可靠基线；随后推进 JPEG batch 和持久缓存，最终再决定高成本 progressive 路径。

## 16. 资料与源码索引

上游文档于 2026-12-02 核查。滚动页面可能变化；实现验收应额外保存对应 tag/commit 和实际构建清单。技术限制来自以下一手来源；资源值、接口及里程碑是本方案的工程建议。

### JWM 基线

- [R1：region.rs][R1]；[R2：tiles.rs][R2]；[R3：worker.rs][R3]。
- [R4：共享图像库][R4]；[R5：JPEG C shim][R5]；[R6：现有磁盘缓存][R6]。
- [R7：历史验收摘要][R7]；[R8：真实区域 probe][R8]；[R9：CI workflow][R9]。

### TIFF

- [T1：TIFFReadEncodedTile][T1]、[T2：TIFFReadEncodedStrip][T2]、[T3：TIFFOpen/ClientOpen][T3]。
- [T4：BigTIFF 设计][T4]、[T5：strile 按需寻址][T5]、[T6：Rust tiff 0.11.3 Decoder][T6]。
- [T7：RGBA 快捷 API 的位深/方向/色彩行为][T7]、[T8：scanline 顺序访问限制][T8]。
- [T9：TIFF JPEG Technical Note #2][T9]、[T10：libtiff codec 参数][T10]、[T11：多页与 SubIFD][T11]。
- [T12：4.7.2 release notes][T12]、[T13：LibTIFF license][T13]、[T14：内存额度 API][T14]。

### JPEG 与替代路径

- [J1：libjpeg API 文档][J1]、[J2：3.2.1 scanline 实现][J2]、[J3：3.2.1 系数缓冲实现][J3]。
- [J4：libjpeg-turbo 3.2.1 release notes][J4]、[J5：许可证][J5]。
- [V1：libvips 文件访问模式][V1]、[V2：JPEG loader][V2]、[V3：TIFF pyramid writer][V3]。
- [O1：OpenSlide Hamamatsu 的 restart 索引][O1]、[O2：OpenSlide generic tiled TIFF][O2]。

[R1]: https://github.com/beamiter/jwm/blob/edd2bd22b06edad26eb9e7de4a41c1356c818507/crates/jwm_apps/src/viewer/region.rs
[R2]: https://github.com/beamiter/jwm/blob/edd2bd22b06edad26eb9e7de4a41c1356c818507/crates/jwm_apps/src/viewer/tiles.rs
[R3]: https://github.com/beamiter/jwm/blob/edd2bd22b06edad26eb9e7de4a41c1356c818507/crates/jwm_apps/src/viewer/worker.rs
[R4]: https://github.com/beamiter/jwm/blob/edd2bd22b06edad26eb9e7de4a41c1356c818507/crates/jwm_content_image/src/lib.rs
[R5]: https://github.com/beamiter/jwm/blob/edd2bd22b06edad26eb9e7de4a41c1356c818507/crates/jwm_content_image/src/scaled_jpeg.c
[R6]: https://github.com/beamiter/jwm/blob/edd2bd22b06edad26eb9e7de4a41c1356c818507/crates/jwm_content_image/src/disk_cache.rs
[R7]: https://github.com/beamiter/jwm/blob/edd2bd22b06edad26eb9e7de4a41c1356c818507/docs/content-suite/README.md
[R8]: https://github.com/beamiter/jwm/blob/edd2bd22b06edad26eb9e7de4a41c1356c818507/crates/jwm_apps/src/viewer/tests/region_native.py
[R9]: https://github.com/beamiter/jwm/blob/edd2bd22b06edad26eb9e7de4a41c1356c818507/.github/workflows/ci.yml
[T1]: https://libtiff.gitlab.io/libtiff/functions/TIFFReadEncodedTile.html
[T2]: https://libtiff.gitlab.io/libtiff/functions/TIFFReadEncodedStrip.html
[T3]: https://libtiff.gitlab.io/libtiff/functions/TIFFOpen.html
[T4]: https://libtiff.gitlab.io/libtiff/specification/bigtiff.html
[T5]: https://libtiff.gitlab.io/libtiff/functions/TIFFStrileQuery.html
[T6]: https://docs.rs/tiff/0.11.3/tiff/decoder/struct.Decoder.html
[T7]: https://libtiff.gitlab.io/libtiff/functions/TIFFReadRGBAImage.html
[T8]: https://libtiff.gitlab.io/libtiff/functions/TIFFReadScanline.html
[T9]: https://libtiff.gitlab.io/libtiff/specification/technote2.html
[T10]: https://libtiff.gitlab.io/libtiff/functions/libtiff.html
[T11]: https://libtiff.gitlab.io/libtiff/multi_page.html
[T12]: https://libtiff.gitlab.io/libtiff/releases/v4.7.2.html
[T13]: https://libtiff.gitlab.io/libtiff/project/license.html
[T14]: https://libtiff.gitlab.io/libtiff/functions/TIFFOpenOptions.html
[J1]: https://github.com/libjpeg-turbo/libjpeg-turbo/blob/main/doc/libjpeg.txt
[J2]: https://github.com/libjpeg-turbo/libjpeg-turbo/blob/3.2.1/src/jdapistd.c
[J3]: https://github.com/libjpeg-turbo/libjpeg-turbo/blob/3.2.1/src/jdcoefct.c
[J4]: https://github.com/libjpeg-turbo/libjpeg-turbo/releases/tag/3.2.1
[J5]: https://github.com/libjpeg-turbo/libjpeg-turbo/blob/main/LICENSE.md
[V1]: https://www.libvips.org/API/current/how-it-opens-files.html
[V2]: https://www.libvips.org/API/current/ctor.Image.jpegload.html
[V3]: https://www.libvips.org/API/current/method.Image.tiffsave.html
[O1]: https://openslide.org/formats/hamamatsu/
[O2]: https://openslide.org/formats/generic-tiff/
