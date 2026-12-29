# PaddleOCR-VL 集成交接文档（工作流② + 完整路径表格路由）

日期：2026-12-10
> **2026-12-29 后续更新（区域原生页面流水线，见 `paddleocr-vl-region-native-pipeline-plan-2026-12-26.md`）：**本文记录的 v5 管线（页均 88.67）不再是 paddleocr-vl 的集成天花板——区域原生流水线全量实测 Overall 95.75（样本口径，CUDA）／95.73（Vulkan），比跨模型基线（样本口径 93.72）高约 2 分。P3-2 已把 paddleocr-vl 的缺省页面管线切到区域原生（带后端条件：GPU 后端缺省即区域原生，CPU 后端 `auto` 保持整页）；本文的 v1–v5 数字与结论按写作时的整页路径口径继续成立，作为该路径的历史记录。
 ｜ 分支：`feat/paddleocr-vl`（43 commits，基于 origin/main `d3c1d2bf`，未推送）
状态：**实现完成 + 正式数字入库（Overall 88.67，partial 0/1651）**；§5 收官（v3）+ 退化回退（v4）+ 薄页救援（v5）收官；实验 A/B NO-GO 归档，实验 C（强制全区域抽样）待跑。完成后不急于合并（用户明确要求补齐后再走 PR）。

> **2026-12-12 结局更新（第三轮，v5 + 实验 A/B）**：页级归因（vs 本地 ovisocr3 全量 91.77）确诊第五失败形态——**早停静默丢内容**（整页解码干净结束但只吐标题/页码，现有一切失败信号盲区，~200 页/12%）。v5：`<250 非空白字符` 触发区域回退 ThinOutput 模式（只增不减守卫，好页字节不变）。
> **正式数字：Overall 88.67（+0.53）**，en 90.34，zh 84.88，text 0.9028，reading 0.8089，**partial 0/1651**，117 min。
> 实验 A（数学记法规范化）NO-GO：净 -0.02，公式 CDM 差距确证为识别质量非记法风格。实验 B（超大表格框守卫 ≥40% 不路由）NO-GO：TEDS -0.162 换不来 text/reading，守卫默认关、机制留档。
> 剩余差距（vs ovisocr3 同 harness ~3.1）：阅读序 ~0.051 + 弥散转写 + 公式 CDM -0.067——模型能力层。实验 C（强制全区域 100 健康页抽样）NO-GO：Overall -1.63（text +0.003、reading 持平、公式 CDM 崩到 0.829）——官方流水线优势是训练内建的（区域原生模型+阅读序头+专用组件），换解码模式追不到；成本也不是障碍（强制区域仅 4.8 s/页）。v5=本集成天花板 88.67。实验 D（fetch_name_1 阅读序假设）DEAD-PREMISE：钉定的 V4 ONNX 无阅读序输出（fetch_name_1=[300] 标量），官方阅读序是 PaddleX 后处理算法，XY-cut 已是同类近似——胶水层杠杆全部收干。**注意：布局框是 4 点四边形（8 坐标），天真按 x0y0x1y1 解码会得到零高度框（probe_fetch1.py 踩坑记录）。**
> 证据链：`benchmarks/omnidocbench/reports/analysis/analysis-paddleocr-vl-routing-v5-2026-12-12.json`。

> **2026-12-11 结局更新（第二轮，v4）**：82 个 v3 退化页（60 个报纸多栏页——整页转写栏序交错乱码+循环，ladder 0/100 救援）由**退化回退**收编：
> 梯次穷尽后仍 degenerated/truncated 的页逐区域重解码（文本 `OCR:` 带重试 + 计划内表格/标题），XY-cut 阅读序（栏优先）重组整页 markdown；好页字节不变
> （v4 全量重扫在非退化页上逐字节复现 v3 预测——三切分分数与 82 页混合替换评测吻合到浮点全精度，管线确定性互证）。
> paddleocr-vl 专用梯次 4→1（采样 1200/64；grid/render/split 梯只烧 30-60 s/死页）。82/82 全部翻转 success，混合门控零回退（TEDS 四位小数不变）。
> **正式数字：Overall 88.14（+1.41）**，en 90.70，zh 83.17（+3.16，救援页以中文报纸为主），text 0.8894（+0.0404），reading 0.7989（+0.0268），
> TEDS 0.8588 持平，CDM 0.8959，low-TEDS 1.5% 持平，**partial 82→0（1651/1651 success，exit 0）**，138.8 min。距 ovisocr3 参考还剩 2.73
> （text -0.039 / reading -0.043 / formula -0.044；表格已反超）。证据链：`benchmarks/omnidocbench/reports/analysis/analysis-paddleocr-vl-routing-v4-2026-12-11.json`。

> **2026-12-11 结局更新（第一轮，v3）**：§5 四项已实施并全量评测收官——v3 管线（表格退化重试 + 标题层级 + 表格涂白原位拼装；**公式臂 NO-GO**，证据与根因见
> `benchmarks/omnidocbench/reports/analysis/analysis-paddleocr-vl-routing-v2-2026-12-11.json`）。
> 正式数字：**Overall 86.73（+2.50）**，table TEDS 0.8588（反超 SLANeXt 0.848），TEDS<0.01 样本 8.3%→1.5%，en 切分 90.40（距 ovisocr3 参考 90.87 差 0.47），速度持平（121 min）。§5-①②③验收达标，④留档待重开。

---

## 1. 背景与决策记录

**目标**：接入 PaddleOCR-VL-1.8（官方 GGUF）作为第三内置模型，并用「route-B 布局 → 表格区域裁剪 → 任务标签路由」修复整页裸转录的表格 TEDS 归零问题。

**关键决策（均已实测背书）**：
- **选型 V4 官方 ONNX 而非社区转 V3**：PaddlePaddle 自营 [`PP-DocLayoutV4_onnx`](https://huggingface.co/PaddlePaddle/PP-DocLayoutV4_onnx)（revision `70eac53301e3c064b848e7c9ec89b30a6f8d65ff`）——第一方转换消除第三方风险，白得四点框/阅读顺序/形变，官方宣称比 V3 快 52%。
- **零 Python 承诺**：布局走 Rust ort（route "B"），表格结构用 paddleocr-vl 自己的 `"Table Recognition:"` 标签（cell-token→HTML），不引入任何 Python 依赖。sidecar（table-engine）的替代分析见对话结论：布局半严格更优可替代；SLANeXt F6 臂对 ovis 文档暂留。
- **触发力**：`--table-routing off|on|auto`，默认 **auto = adapter 键控**（paddleocr-vl 开、ovisocr2/3 关零成本）。用户确认的设计。
- **prompt 实证**：裸 `"OCR:"` 会丢双栏页整列——pack 冻结字节带 `User:/Assistant:` 脚手架（`"User: OCR:\nAssistant:\n"`）是功能必需；且模型是严格任务标签驱动，自然语言指令无法改变输出格式（实验 NO-GO，见 `49fd289b`）。

## 2. 正式数字（OmniDocBench v1.6 全集 1,651 页，官方 quick_match）

| | 裸转录（off） | **路由（auto）** | ovisocr3 参考 |
|---|---|---|---|
| **Overall all** | 58.19 | **84.24（+26.05）** | 90.87 |
| Overall en / zh | — | 87.05 / 77.80 | — |
| 文本块 | 0.852 | 0.848 | 0.928 |
| 公式 CDM | 0.892 | 0.892 | 0.940 |
| **表格 TEDS** | **0.0021** | **0.7876** | 0.848 |
| 阅读顺序 | 0.759 | 0.768 | 0.842 |

**速度账本**：路由全集 135.2 min（中位 2.67 s/页，12.2 页/分）；裸转录 94.1 min（1.38 s，17.5 页/分）。`--table-routing off` 精确复现快速路径。

**方法论（重要，勿重蹈）**：
- **子集直接跑 quick_match 无效**——1651-GT 模糊配对在部分预测集下失真（对照实验实锤：裸/路由子集分数同为崩溃值且互相一致）。正式数字只用全量预测集评测，或用**混合替换法**（全集预测中仅替换目标页）做控制变量。
- 两次独立测量（混合法 66.19@30.8% 覆盖 → 全量 84.24@~97%）线性吻合，方法互证闭环。

分析档案：`benchmarks/omnidocbench/reports/analysis/analysis-paddleocr-vl-{integration-baseline,table-prompt-experiment,table-routing,full-routed}-2026-12-*.json`

## 3. 已完成（19 commits 分层）

| 层 | 内容 | 关键文件 |
|---|---|---|
| 探针 | inline MTMD marker 支持 | `src/ocrx-runtime/src/bin/mtmd-generate-probe.rs` |
| 协议 | `ocrx-paddleocrvl` crate：adapter + **cell-token→HTML 转换器** | `src/ocrx-paddleocrvl/src/{adapter,html}.rs` |
| 模型 | builtin manifest（BF16 单 profile，钉 `160d75ae`）+ catalog/白名单 | `src/ocrx-models/src/builtin/paddleocr_vl.rs`、`catalog.rs`、`custom/{mod,manifest}.rs`、`lib.rs` |
| 布局 | **route-B 资产链**（V4 官方 ONNX 钉版）+ route 校验 A→A\|B | `assets/manifests/pp-doclayout-v4-onnx/<rev>/layout-onnx.json`、`src/ocrx-models/src/layout.rs`（`onnx_layout_manifest`） |
| 布局 | **`ocrx-layout` crate**（ort 检测器：预处理/推理/解码） | `src/ocrx-layout/src/{lib,detector}.rs` |
| 路由 | **表格路由门控**（检测→裁剪→标签解码→HTML 拼装） | `src/ocrx-scan/src/ocr/table_routing.rs`、`window.rs`（`apply_post_decode_gates`，原 `apply_reread_gate`）、`app.rs`（`RereadArms.table_routing`、`TableRoutingSetup`）、`compatibility.rs`（`with_table_routing`） |
| CLI | `--table-routing` 旗标 + 解析器 + DocumentOptions 组装 | `src/ocrx-cli/src/main.rs` |
| 文档 | 模型契约（README 中英 + THIRD_PARTY_NOTICES 中英） | 同名文件 |

测试：874+ 全绿（含 12 个转换器测试、5 个检测器测试、7 个路由门测试、真模型集成门 `real_model_finds_the_gt_table_on_a_subset_page`——env 门控 `OCRX_LAYOUT_MODEL`/`OCRX_LAYOUT_TEST_IMAGE`）。clippy 清零。

## 4. 关键技术事实（避免重新踩坑）

1. **I/O 契约**：ONNX 输入 `im_shape/image[1,3,800,800]/scale_factor`；输出 `fetch_name_0` [300,10] = `[cls_id, score, 四点×8]`。**传 `scale_factor=[1,1]` 得 800 空间坐标**（绕开 paddle graph 内部 rescale 顺序坑），Rust 侧自行 ×W/800、×H/800 映射。23 类标签表在 `ocrx-layout/src/lib.rs::LABELS`（table=21）。
2. **预处理**：官方 inference.yml = 800×800 INTER_CUBIC **拉伸**（非 letterbox）、/255、NCHW；Rust 用 image crate CatmullRom，真模型门 IoU≥0.9 已验证。
3. **chat template**：`<|begin_of_sentence|>User: <图>OCR:\nAssistant:\n`，运行时 marker 前置组合与官方顺序实测等价；`chat_template.jinja` 在 GGUF 仓库可作权威参考。
4. **100 个退化页是存量问题非路由回归**（两臂都是 100/6.1%——表格密集页整页转录重复循环，ladder 救不回）。注意 bash 管道里 `$?` 取的是 tail 的退出码，`cmd | tail; echo $?` 会撒谎。
5. ** GGUF/ONNX 快速下载走 ModelScope**（11MB/s；hf-mirror ~100KB/s；HF 直连不通）。仓库资产链 URL 仍钉 hf-mirror（与 V2 链一致）。
6. **o3 分支半成品在 stash**：切回 `feat/o3-degeneration-escape` 后 `git stash list` 找 `o3-wip: image dep in ocrx-runtime`（Cargo.lock 一行）pop 回来。

## 5. 待办：四项分数补齐（预计 +6~7 → Overall ≈ 91）

分量差（vs ovisocr3 90.87 的 6.63）：text -8.0 / reading -7.4 / table -6.0 / formula -4.8，各 ≈ ¼ 权重。按性价比顺序：

### ① 表格任务退化重试（~+2.2）
- **现状**：55/665 表样本 TEDS≈0，部分是表格任务自身重复循环（成功表均分 0.890 已超 SLANeXt 0.848）。注意：100 个退化页是**主解码**存量，与本项正交。
- **实施**：`table_routing.rs::SessionTableTagDecoder::decode_table` 检查 `finish_reason == RepetitionLoop`（或 HTML 转空）→ 带 `TaskRequest.retry_sampling`（机制现成，ovis ladder 同款）重试一次；仍败则跳过（现有 skipped 计数通道）。
- **验收**：全集重扫后 `TEDS<0.01` 表样本占比从 8.3% 显著下降；逐表报告见 `reports/paddleocr-vl-full-routed-all_quick_match_table_per_table_TEDS.json`。

### ② markdown 标题拼装（~+2.0）
- **现状**：text 0.848 vs 0.928 的主因——裸转录无标题层级（GT 要 `#`）。
- **实施**：title 裁剪→转写→文本匹配→包 `#`：检测 `paragraph_title`/`doc_title` 区域（类别已在 LABELS）→ 每个区域小裁剪 → `"OCR:"` 短解码（几 token）→ 归一化后在整页 markdown 中匹配该行 → 前缀 `#`（doc_title 一级、paragraph_title 二级）。匹配失败静默跳过。
- **注意**：title 解码是逐区域 VLM 调用——title 很短，单页成本可控；放同一个 post-decode 门内、复用 gate 的 session 借用模式。

### ③ 表格原位拼装（~+1.9）
- **现状**：表格 HTML 追加页尾（`apply_table_routing` 尾部拼接段），reading order 受位置错位影响。
- **实施**：复用 reread 的 splice 先例（`splice_m4m5` 模式）或 white-out 方案——路由页在**整页编码前**把表格 bbox 涂白（`RenderedPage.rgb8` 就地涂白），模型不再转录表格正文（消 text 重复），HTML 按阅读顺序拼回。**涂白要在整页 decode 前做** → 路由门需从 post-decode 移到 post-render/pre-decode（`window.rs` 渲染循环内、`recognize_window` 之前；serial 路径在 `serial_attempt_outcome` 的渲染后段）。这是四项里唯一的管线位置手术。
- **验收**：reading_order 与 text 同时抬升；对照协议用混合法。

### ④ 公式标签路由（~+1.2）
- **现状**：formula CDM 0.892 vs 0.940，display formula 未隔离。
- **实施**：检测 `display_formula` 区域 → 裁剪 → `"User: Formula Recognition:\nAssistant:\n"` → 输出 LaTeX → `$$...$$` 拼装（或 ③ 的涂白+原位拼装一并处理）。转换器无需新写（公式输出就是 LaTeX 文本，直接透传）。

### 收尾（全部完成后）
- 全量路由重扫 + 三切分评测（SOP 见 §6）→ 预期 Overall ≈ 91；
- 更新 `analysis-paddleocr-vl-full-routed` 的 residuals 段；
- README/zh 的 `--model` 行已是三模型（`0b022868`）。

## 6. 评测 SOP（逐字命令）

```bash
# 全量路由扫描（~135 min, GPU；速度账本自动落 scan-summary.json）
cd benchmarks/omnidocbench
OCRX_MODEL_CACHE=/d/Develop/OCR-CLI/spike/vl18-load/model-cache \
  /d/Develop/OCR-CLI/target/release/ocrx.exe scan pdfs -o scans/<ARM> \
  --model paddleocr-vl --dpi 300 --non-interactive --progress off --log-level warn

# 导出（--stems 仅子集扫描时需要）
./.venv/Scripts/python.exe ../../scripts/export-omnidocbench-predictions.py \
  --scans scans/<ARM> --mapping pdfs/mapping.json --out predictions/<ARM> \
  [--stems pdfs-table-e1e2-stems.txt]

# 评测（三切分；**不要在部分预测集上跑**——见 §1 方法论）
PY=./.venv/Scripts/python.exe
for split in all en zh; do
  case $split in all) filt="";; en) filt="--filter language=english";; zh) filt="--filter language=simplified_chinese";; esac
  "$PY" ../../scripts/run-omnidocbench-eval.py --benchmark-root . \
    --gt dataset/OmniDocBench.json --predictions predictions/<ARM> \
    --name "<ARM>-$split" --workers 8 $filt
done
```

Docker 镜像已在（`ghcr.io/zeng-weijun/omnidocbench-eval:repro-ubuntu2204`，Docker Desktop 需在运行）。报告落在 `reports/<name>_*`（git 提交目录）。

## 7. 构建环境备注

- **release+cuda**：`cargo build --release -p ocrx --features cuda`。CUDA 编译需 `CMAKE_GENERATOR=Ninja` + ninja 在 PATH（`"/d/Program Files/Microsoft Visual Studio/2022/Community/Common7/IDE/CommonExtensions/Microsoft/CMake/Ninja"`；CUDA 12.4 的 VS toolset 集成缺失时 VS 生成器会报 "No CUDA toolset found"）。增量构建 ~30s-5min（llama.cpp 产物有缓存）。
- **模型缓存**：`OCRX_MODEL_CACHE=/d/Develop/OCR-CLI/spike/vl18-load/model-cache`（已装配 VL-1.8 GGUF+mmproj、V4 layout.onnx；均可由资产链自动下载替代）。
- 单测：`cargo test --workspace`（874+）；真模型布局门：`OCRX_LAYOUT_MODEL=<onnx> OCRX_LAYOUT_TEST_IMAGE=<png> cargo test -p ocrx-layout -- --ignored`。
- **python heredoc 陷阱（本会话反复踩）**：工具链会把 heredoc 里的 `\\n` 折叠成真换行——写含字面反斜杠的替换用 `chr(92)` 构造，或写成脚本文件执行。

## 8. 素材与产物位置

- spike 工作区（gitignore）：`spike/vl18-load/`——模型缓存 `model-cache/`、V4 ONNX `v4-onnx/`、实验脚本 `scripts/`、报告 `out/`（spike 报告 `out/spike-report.md`）
- 跑分产物：`benchmarks/omnidocbench/{scans,predictions}/paddleocr-vl-*`（扫描/预测 git 忽略）、`reports/paddleocr-vl-*`（已提交）
- 表格子集：`benchmarks/omnidocbench/pdfs-table-e1e2/`（150 页）+ `pdfs-table-e1e2-stems.txt`
- 两臂全量扫描：`scans/paddleocr-vl`（裸）/ `scans/paddleocr-vl-full-routed`（路由）
