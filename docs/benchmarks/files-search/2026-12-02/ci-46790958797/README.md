# CI 46790958797：真实图形试跑，正式矩阵被门禁阻止

本轮在隔离的 Ubuntu CI runner 上实际执行了 **6 次 10K / fresh 图形试跑**，结果为 **5 次 timeout、1 次 failed、0 次有效成功**。试跑门禁未通过，因此计划中的 12 个正式状态全部保留为 `not_run`，没有开始正式图形测量。独立执行的 JWM index-worker attachment 组件测量在 10K、100K 上各取得 30 次有效观测，单独列在下方。

这些试跑保留了真实查询结果、原生目标选择和失败日志。没有任何一条记录完成“查看器读取内容、验证哈希并显示内容”的证据链，所以**本轮不提供三个文件管理器的端到端 P50/P95、成功操作数或性能排名**。原始失败状态保持不变；也不把基准查看器与无障碍适配器的故障归为文件管理器搜索错误率。

## 来源与归档完整性

- [GitHub Actions run 46790958797](https://github.com/beamiter/jwm/actions/runs/46790958797)，源码提交 [`26e13eeb5b65f5d56351f7efc0ca89620dd93b53`](https://github.com/beamiter/jwm/commit/26e13eeb5b65f5d56351f7efc0ca89620dd93b53)。
- [原始 artifact 15562730522](https://github.com/beamiter/jwm/actions/runs/46790958797/artifacts/15562730522)，ZIP 大小 `32799854` 字节；SHA256 为 `3c883d5cf05cac6c39d92a75717924370f8d33dd269d01f16007d10110c267ba`。原始 artifact 的到期时间为 `2027-01-01T02:02:56Z`。
- [diagnostic-evidence.tar.gz](diagnostic-evidence.tar.gz) 永久保存本轮 **284 个原始证据文件**，解压文件合计 `2649485` 字节；压缩包 `484513` 字节，SHA256 为 `b42fe4b1dad46269e506a5071b13e474f270c3d6c4ea0c15cc6a78644b375e3a`。
- 每个入选文件均与已校验 ZIP 内原始字节逐一核对；路径检查拒绝绝对路径、上级路径、反斜线和符号链接。归档重复编码两次字节完全相同，随后解包逐项重算大小和 SHA256。[files.sha256.json](files.sha256.json) 记录全部原始文件清单，[archive.json](archive.json) 记录归档元数据。
- 只排除 `120003` 个可再生成的语料文件和 `62` 个临时私有 profile 文件。正式与试跑目录的语料 manifest、worker 配置、trials、trace、截图、无障碍树、构建证据、应用日志、组件原始日志及逐进程资源记录均保留。原 CI 生成的 `independent-audit/audit.json` 也在压缩包内；本目录的独立审计是下载后另行产生的复核文件。

所有下文提到的 `pilot/...`、`index-profile-.../...` 路径均相对于压缩包根目录。本目录另外提供原始摘要的便捷副本，未更改其中的数据。

## 实际环境

| 项目 | 原始记录 |
|---|---|
| 系统 | Ubuntu 24.04.5 LTS；Linux `7.0.0-1020-azure`；x86_64 |
| CPU / 内存 | AMD EPYC 9V74 80-Core Processor；4 个逻辑 CPU；`16367500 KiB` 内存 |
| 文件系统 | 原探测记录为 `ext2/ext3` |
| 图形环境 | 私有 Xvfb X11，`1600×1000×24`；`GDK_BACKEND=x11`、`GSK_RENDERER=cairo` |
| JWM Files | release；提交 `26e13eeb...`；二进制 SHA256 `3b855b7d00fedd2e666f29f640740e8f51168b49ba4405bf32bd2779f1fa8cff` |
| Nemo | Ubuntu 包 `6.0.2-1ubuntu2` |
| Nautilus | Ubuntu 包 `1:46.4-0ubuntu0.2` |
| 系统页缓存 | `unknown`；未执行全局清缓存 |

完整来源见 [hardware.json](hardware.json)、[applications.json](applications.json) 和 [preflight.json](preflight.json)。这是 CI runner 的真实环境，不与本地受限环境中的 Nemo 6.4 / Nautilus 48 包混用。保存的 X11 framebuffer 也不等于物理显示器呈现延迟测量。

## 图形试跑与正式状态

试跑 run ID 为 `search-20261202T015918Z-adf65ce9`，每个应用各尝试两个重复文件名目标，超时设为 `20000 ms`。方法为 `xtest-to-atspi-visible-and-x11-capture-v2`。v2 在打开 Nemo / Nautilus 结果前等待原生搜索完成，属于旧方法诊断数据，不能混入后来把完整结果集检查移到停表后的 v3 正式结果。

| 试跑状态 | 尝试数 | 有效成功 | timeout | failed | 原始记录的原因 |
|---|---:|---:|---:|---:|---|
| JWM Files，10K，fresh | 2 | 0 | 2 | 0 | 共用文本查看器未确认读取并绘制目标内容 |
| Nemo，10K，fresh | 2 | 0 | 1 | 1 | 001：实时表格 cell 在保存的树中无对应节点；002：查看器未确认内容 |
| Nautilus，10K，fresh | 2 | 0 | 2 | 0 | 适配器未从搜索 entry 读回完整查询 |

原始 [pilot-index.json](pilot-index.json)、[pilot-REPORT.md](pilot-REPORT.md) 与 [pilot-gate.json](pilot-gate.json) 保留试跑结果。6 / 6 的端到端试跑未完成，只说明本轮适配器没有取得有效观测；不能作为应用的搜索失败率。

正式 run ID 为 `search-20261202T020108Z-eeb3d168`，计划每状态 30 次，实际 `preflight_only=true`。JWM Files、Nemo、Nautilus × 10K / 100K × fresh / reused 的 **12 个状态均为 `not_run`**，每个状态保留一条说明记录，原因原文为 `preflight-only requested; no graphical trial attempted`。正式尝试数为 0，错误率、P50/P95 和操作数统计均为 `null`。详见 [index.json](index.json)、[REPORT.md](REPORT.md)、[schedule.json](schedule.json)。

[workflow-jobs.json](workflow-jobs.json) 显示安装依赖、构建 release、索引组件测量、证据保留和上传都成功完成。试跑门禁失败后，正式矩阵步骤按设计返回未通过；不是依赖安装失败，也不是整轮没有执行。

## 原图与失败分类的独立复核

[independent-audit.json](independent-audit.json) 复核了全部 **18 条 native 记录**、trace/receipt 绑定及 **9 个截图引用 / 7 张唯一 PNG**；没有发现证据结构不一致。结论仍为 `no_successful_observations`，退出码为 **3**。成功样本的结构与视觉总判定为 `null`，不会将零观测视为审计通过。

由于没有成功样本，自动成功帧 OCR 的次数为 0。另行对全部 7 张唯一原图逐张进行直接视觉检查、原始 RGB 解码及补充的离线 Tesseract 5.5.0 英文 OCR，完整 OCR 原文与原始 PNG SHA 保存在 [pixel-review.json](pixel-review.json)。OCR 是事后辅助证据；识别失败需要人工复核，不能产生应用失败，也不能把原始失败改成成功。

### JWM Files：原生揭示与目标选择已发生，共用查看器崩溃

两个 `first-and-both` 原图都完整显示 `projects/alpha/records/机房交接.txt` 与 `projects/beta/records/机房交接.txt`。001、002 的 trace 分别记录从 UI 观察到 beta、alpha 所在父目录、原生搜索窗口关闭和目标行选中；失败帧对应这两个目录，并显示“已交给系统应用打开”。

但两份应用日志 `pilot/00-jwm-files-10000-fresh/application-240008602378.log`、`application-260732489250.log` 都记录基准文本查看器在导入 GTK 时发生 GI 版本冲突：

```text
ImportError: Requiring namespace 'Gdk' version '3.0', but '4.0' is already loaded
```

这证明共用查看器实际启动后失败，没有产生内容绘制和哈希验证的完成证据。两条原始 timeout 保留，不从目标已选中、打开命令已发出反推端到端完成时间。

### Nemo：路径已完整展开，分别遇到树快照竞态与同一查看器故障

原图中的 Name 与 Location 列完整显示两个重复文件名及 alpha / beta 父目录，没有在关键路径处省略。001 的失败原因是适配器读取的实时表格节点无法在先前保存的无障碍树内定位，属于实时表格与快照之间的对应失败；截图本身已显示两个结果。

002 的失败帧显示 alpha 行被选中。其 `pilot/01-nemo-10000-fresh/application-284083558465.log` 包含与 JWM 相同的 Gdk 3 / 4 冲突，因而也没有查看器内容确认。两种故障均没有被重写为 Nemo 的搜索性能结论。

### Nautilus：查询与结果实际可见，旧适配器未读回文本

两次失败截图的字节相同，实际显示完整查询“机房交接”、两个目标文件及各自 alpha / beta 父目录。原始树的 frame title 为 `Search for “机房交接”`，而搜索容器 entry 87 的 `text` 为空。因此旧记录中的 query-readback timeout 不能被解释为查询没有输入或搜索没有发生。

[Nautilus 46.4 的 `nautilus-query.c`](https://github.com/GNOME/nautilus/blob/46.4/src/nautilus-query.c) 中，`nautilus_query_set_text` 保存清理空白后的查询，`nautilus_query_to_readable_string` 用保存的查询生成搜索标题；[同版本 `nautilus-query-editor.c`](https://github.com/GNOME/nautilus/blob/46.4/src/nautilus-query-editor.c) 的 editor 派生于 `GTK_TYPE_WIDGET`、设置 SEARCH_BOX 角色，并持有内部 `gtk_text_new` 控件。该源码与保存的树、截图共同支持“容器与内部文本实现不同，旧读取路径不足”的适配解释；这里没有补写一次成功观察。

## 单独的 JWM index-worker attachment 成本

原生 GUI 试跑结束后，现有 Rust `index_worker::tests::search_build_breakdown` 的 `attach` 模式在 10K、100K 上各运行 **30 个独立进程，30 次成功、0 次失败**。这些样本只测组件 attachment / ready，不含 GUI 输入、首帧、结果选择或内容打开，不计入任何 native 状态的 30 次要求。

| 语料 | attachment P50 / P95，ms | 进程 user CPU P50 / P95，ms | 进程 system CPU P50 / P95，ms | 进程 peak RSS P50 / P95，KiB |
|---|---:|---:|---:|---:|
| 10K | 242.785 / 290.842 | 196.1415 / 239.352 | 62.1045 / 68.638 | 34904 / 34904 |
| 100K | 2538.416 / 2559.344 | 2024.271 / 2055.950 | 533.9695 / 567.061 | 56062 / 56360 |

P50 为中位数，P95 使用 nearest rank。CPU 与 RSS 来自每个独立子进程的 `os.wait4` 原始资源值：CPU 为整个进程的 user / system 时间；RSS 为 Linux `ru_maxrss` 的整个进程最大值，单位 KiB，**不是相对基线增长量**。这些值与 attachment 的 Rust 内部时钟作用域不同。

[index-attachment-audit.json](index-attachment-audit.json) 独立复核 60 份 Rust 原始日志和 60 份逐进程资源 JSON 的 SHA、退出码、语料 manifest、文件/目录数量、60 个独立 PID、原始 CPU/RSS 字段及重算统计；全部一致。原始摘要另见 [10K](index-10000-summary.json)、[100K](index-100000-summary.json)。测试二进制 SHA256 为 `c46f238908d21eb85e95d046f15efc255750065b0b87f470b4329519c89da151`。

持久化索引磁盘大小和写入量未独立测量，保留为 `null`。源码使用内存 SQLite 属于实现属性，不能写成实测磁盘成本为 0。此轮保留的是可审计的失败试跑和组件成本，尚不具备文件管理器端到端比较所需的有效观测数。
