# P-A′-1 Spike 方案:o3 解码退化逃逸(2026-12-03,v3 2026-12-05)

**性质:** spike(机制假设验证),非特性承诺;**判据先冻结、后跑数**
**v3 修订:** 按复审 `docs/review/o3-degeneration-escape-spike-plan-2026-12-03-review.md`(2026-12-05,
BLOCKED)解除 BLK-1..4 并采纳全部非阻断修正;配套冻结 manifest 落档
`docs/develop/spike-assets/o3-escape-spike-manifest.json`(下称 **manifest**)
**基线:** main @ `51079499`。数值锚点 = M4.3 证据链:t4-on(Vulkan 二进制 + GPU SLANet 引擎,
P2b 默认翻转后的默认路径)Overall **91.72** / TEDS 0.8396 / text_edit 0.0650;本方案全部取证
(analysis JSON §`pa_prime_step1_forensics_2026_12_03`)即取自该 run 的产物
**依据:** `benchmarks/omnidocbench/reports/analysis/analysis-m4x-preplanning-verification-2026-12-02.json`
(A 类 6 页/10 键,oracle +0.38 Overall)

> 口径备注:README 当前质量表为 CUDA 90.10(NVIDIA 默认)/ Vulkan 90.87(质量上限)两行,
> 尚未携带 91.72 行(91.72 = Vulkan 二进制 + GPU SLANet 引擎的 m43 gamma/t4 证据链)。
> 本 spike 全程 pin `--device vulkan`,与取证口径一致。

## 1. 背景与假设

A 类退化页的特征:重试梯子全部开火(o3 有效上限 4 次,已耗尽)仍未逃逸——jiaocai 4 连尝试后
输出彻底为空,Guardian 把字节级重复的表格对(645/645)直接写进输出。o2 在同批页面全部正常
(1.00/0.99/0.93…),说明这不是内容难度,是 o3 特有的解码吸引子。

- **H1(主):** o3 梯子对 A 类页**实际只试过一个有效扰动点**(penalty 1200/64;rung2 对 o3 是
  自知的 no-op,rung3 的分栏在竖版页上大概率未触发,见 §2)。扰动空间(penalty×window 扫描、
  渲染比例、DPI 重栅格化、提示变体)几乎未开发;存在某个改变解码分布的扰动,能让多数 A 类页逃逸。
- **H2(弱,随动验证):** 逃逸页质量可接近 o2 水平(oracle 意义 +0.38;实际以 paired dTEDS 记账)。

## 2. 现有机制盘点(main @ 51079499 代码事实)

- **梯子按适配器分派**(`src/ocrx-scan/src/state.rs` `ladder_for_adapter`):
  ovisocr3 走 `OVISOCR3_DEGENERATION_RETRY_LADDER`(sampling 先行);其余适配器走全局冻结梯子;
  自定义模型继承其声明适配器的梯子(custom-model §9.1)。
- **attempts 口径(v3 修正):** 全局常量 `ATTEMPTS_MAX = 1 + DEGENERATION_RETRY_LADDER.len() = 5`
  (state.rs:104);**OvisOCR3 的有效上限 = 1 + 3 = 4**,来自其自身 3-rung 梯子与 window.rs 的
  终止条件——取证中的 attempts=4 即 o3 有效档耗尽。两种口径不得混写。
- **o3 梯子全貌:** rung1 `sampling = penalty(1200 milli, window 64)`(确定性链 penalty→greedy,
  无随机源);rung2 `image_tokens = 2048`(**代码注释自证对 o3 是 no-op**,基础预算已为 2048,
  E1 证据:重渲染字节相同,只有采样变化能救);rung3 `column_split`(whitespace-valley 分栏,
  "最重的 rung,仅末位")。
- **A 类页实际面对的扰动 = 1 个实点 + 1 个自认 no-op + 1 个存疑 rung**:
  rung3 在竖版页(jiaocai 原图 408×573)是否触发过分栏,S1 逐页核对(归因项,非候选)。
- **渲染通道两条不同的臂(v3 拆分,不得混同):**
  - **C3a ratio 重采样**:`DegenerationRetryStep.perturbed` 经 `render_perturbed`
    (`src/ocrx-scan/src/render/pdfium_owner.rs:848-865, :280-321`)按比例重采样已渲染位图——
    **载体已接线**;
  - **C3b DPI 重栅格化**:从源 PDF 以更低 DPI 重新光栅化(300→200/150)——**另一种输入变化**,
    载体是渲染 DPI 参数,须独立命名、独立记录、独立归因。
- 正常解码冻结:`GenerationParams` = greedy(temperature_milli 0)、thinking off、max 16384。
  **backend 在任务边界拒绝一切非贪婪/思考请求**(`src/ocrx-runtime/src/backend.rs`:
  `temperature_milli != 0 || thinking` → `InvalidTask`,"frozen greedy/no-thinking contract only"),
  且 `InferenceRequest`/`WorkerTask` 无 thinking 字段——C2 因此从本轮矩阵删除(见 §3)。
- 退化检测:o3 的 A 类页全部 `termination=eos`——repetition 环早停在 o3 上从未触发,退化全靠
  事后标志兜底。独立的检测补盲修复面。
- 后端事实:CUDA 为 NVIDIA 安装默认(90.10),Vulkan 为质量上限(90.87),后端数值差异
  ~0.8 Overall。spike 全程 `--model ovisocr3 --device vulkan` 双 pin(D-50 先例)。
- spike 载体先例:`src/ocrx-runtime/tests/ovisocr3_spike.rs`、`scratch/backend-sampling-spike`、
  `docs/develop/spike-assets/`(boundary jsonl 协议)。
- **boundary jsonl 的边界(v3 修正):** `BoundarySample`
  (`src/ocrx-scan/src/boundary.rs:17-51`)仅含图像哈希/尺寸、prompt 哈希、token 网格、
  retry_sampling、outcome——**不含** render audit、DPI/ratio、termination、degenerated、
  raw 引用、表格键、墙钟。S2 记录改用 spike 专用 schema(manifest §`record_schema_escape_scan_jsonl`),
  与 boundary jsonl 互补而非替代。

## 3. 候选矩阵(v3:14 个固定配置,全量冻结于 manifest §`frozen_configs`)

| 臂 | 内容 | 载体 | 配置数 |
|---|---|---|---|
| C1 | penalty×window 扫描:{1050/64, 1150/64, 1300/64, 1400/64, 1200/32, 1200/128} | 现有 RetrySampling,harness 直驱 | 6 |
| C3a | ratio 重采样 {1:2, 3:4} | `perturbed` 字段(已接线) | 2 |
| C3b | DPI 重栅格化 {200, 150} | 渲染 DPI 参数(harness 从源 PDF 重渲染) | 2 |
| C4 | 提示后缀变体(反空白 / 表格在场;逐字文本冻结于 manifest;**拼接字节冻结于 manifest §`prompt_construction_rule`**——基础 prompt 逐字节 + 0x0A + 后缀逐字节,base/final 双 sha 逐点记录,v3 复审注意事项落实) | prompt suffix,仅重试臂,prompt_version 入身份 | 2 |
| C6 | 预声明固定组合:C1p1300w64×C3a1:2;C1p1150w64×C3b200 | 同上 | 2 |

**已排除臂(manifest §`excluded_arms`,与矩阵一并冻结):**
- **C2(thinking)删除**:backend 在任务边界硬拒绝(`InvalidTask`),现有直驱先例无法使其生效;
  计入"全矩阵零逃逸"会使 NO-GO 证据无效。延后条件:若本 spike 出现指向 think-吸引子的部分信号,
  另立 `GenerationParams.thinking` 协议扩展小项目后再议。
- **C5(强制分栏)撤销**:已是 o3 rung3;转为 S1 归因项。

**裁决纪律(冻结于 manifest §`promotion_rule`):**
- 14 个配置各为**一套固定配置**,统一应用于 6 页;**禁止跨配置逐页 best-of**;
- 配置全集即上表,**任何结果产生后不得追加参数点**;
- 晋级排序:逃逸页数 ↓ → 10 键 mean dTEDS ↓ → 载体简单度 ↑;S3 通过者中排名最高且仅一名进 S4;
  C6 组合作为独立配置过门,绝不事后合并。
- **逐臂可执行性预检(S1 输出):** 每臂在 S2 前先在 1 页试运行;`not_run`(基建失败/被拒)与
  `invalid`(缺键/解析失败)逐点记录;**S2 的"全矩阵零逃逸" NO-GO 只统计可执行点**,
  not_run/invalid 单独呈报。

## 4. 冻结判据

**配对口径(冻结于 manifest §`pairing_rule`):** `d = candidate_TEDS − teds_t4on_baseline`,
以 manifest §`frozen_table_keys` 的 10 个官方键为准(逐键 t4-on 基线已冻结);**10 键全保留**,
缺键/解析失败 = 响亮失败(该点 invalid,该配置 G2 FAIL),**永不缩分母**。

**S2-0 先行交付(任何裁决之前,复审"最小材料"对应项):**
1. 一份符合新 schema 的**真实样例**(boundary/raw/评分三链齐备,可逐点复算 escape、dTEDS、墙钟);
2. 同机基线成本报告(G4 基线 p99,口径见下)。

**S2 观测门(非判定):** 任一**可执行**配置使 ≥1 页逃逸 → 进 S3;可执行矩阵零逃逸 →
**NO-GO,A 类线关闭**,残池归 M1;not_run/invalid 呈报但不计入。

**S3 判定门(6 页冻结集;每个候选配置独立过门):**

| 门 | 判据 |
|---|---|
| G0 确定性(v3 新增;**G0′ 2026-12-08 批准重定界**) | ~~双跑逐字节一致~~ → **双跑质量稳定性**:过观测门的配置在同一构建、同一输入上双跑 6 页,逐页 10 键 dTEDS 键和的跨轮 |delta| ≤ 0.05;任一页超差即 FAIL。依据:字节判据与产品在档事实冲突("byte-exact is not a GPU-era guarantee",41e84dd8),退化页恰在解码决策边界上;实测字节层漂移下质量层 delta = 0.0000。双跑记录以 `run_id` 区分、`replicate ∈ {1,2}` 标注,按运行文件隔离(`escape-scan-<run_id>.jsonl`) |
| G1 逃逸 | ≥4/6 页产出非退化、含表输出(jiaocai 要求非空输出) |
| G2 质量 | 10 键 paired mean dTEDS ≥ +0.10;单键回退(d < −0.02)≤1 个;缺键/解析失败即 FAIL |
| G3 零牵连 | 金集 30 页产物与改动前逐字节一致,`--device vulkan` + `--model` 双 pin(金集清单按 D-15 以新代次重建) |
| G4 成本 | 基线:6 页现行产品梯子重跑的逐 attempt 墙钟(同机 RTX 4090 D、同构建哈希、批深 1、弃首次热身),p99 取全部基线 attempt 样本;门 = **同页配对中位比率 ≤ 1.5**(候选 attempt vs 基线同序 attempt),候选 p99 另报不设门 |

**S4 全量门(1,651 页 + 官方 eval,Vulkan + GPU SLANet 引擎口径):**

- Overall ≥ 91.72,且 CDM / TEDS 回吐 ≤ 0.05pt(**m2 教训条款:分量必须全量复验**);
- A 类 10 键逐键台账入档;坏页账本 ≤ t4-on 账本;
- **退化语料零回归(v3 具体化):** 语料 = `benchmarks/omnidocbench/degeneration-v0.1/`,
  冻结资产 = `assets/regression/omnidocbench-degeneration-v0.1/`;比较口径 = 同构建/同模型/同后端
  下语料页改动前后各跑一轮,逐页比对 `degenerated` 标志与页产物(非退化页 md 逐字节一致;
  退化页终止/标志语义一致),沿 `docs/test/reports/repetition-degeneration-gate-2026-10-31.md`
  的门禁四规则执行;
- **CUDA 面为产品启用前置门(v3 升格,非可选跟进):** 机制 GO 后,若扰动通道进入产品,
  必须先在 CUDA 上通过**完整同门验证**——不只 G0/G1/G3,还包括 CUDA 自身口径的 G2(质量:
  CUDA 面官方 eval 的 mean dTEDS 门)与 G4(成本:CUDA 配对中位比率门,基线重测)——
  全门通过才允许在 NVIDIA 默认面启用(v3 复审注意事项落实)。

## 5. NO-GO 与退出

- S2 可执行矩阵零逃逸 → 线关闭,判定入 `analysis-o3-degeneration-escape-spike.json`
  (附 not_run/invalid 清单)。
- S3 过、S4 回吐超限 → 方案回炉,或收窄启用条件(如仅对 `empty_ocr_output` 签名启用新扰动)。

## 6. 执行安排

- 分支:`feat/o3-degeneration-escape`(基于 main @ `51079499`;S2 阶段不改产品代码,spike harness 先行)。
- S1(半天):① rung3 分栏在 6 页的触发归因(逐页 audit);② C3a `perturbed` 通路核对;
  ③ 6 页 raw 画像;④ **逐臂可执行性预检**(含 C3b 的 harness 重渲染通路验证);
  ⑤ manifest 与本方案的交叉核对(键名/路径/基线值一致性)。
- S2-0(半天):真实样例 + 基线成本报告(见 §4)。
- S2-1(GPU):14 配置 × 6 页,单点 ~10s 量级,总耗时约 15 分钟。
- 明确不做:不动正常路径解码参数;不碰 B 类(P-A′-2 另案);不改 attempts 上限;
  不引入随机采样源(确定性契约保持,G0 门验收);不在本 spike 触碰 CUDA;
  不在本 spike 做 thinking 协议扩展(C2 延后条件见 §3)。

## 7. 决议与后续(2026-12-08,用户批准)

1. **G0′ 重定界:批准**——确定性门从"双跑逐字节一致"改为"双跑质量稳定(逐页键和 |Δ| ≤ 0.05)",字节一致性保留在普通页产品金集(已验证 30/30)。
2. **G4 分母政策:不改规则(2026-12-08 用户裁定)**——冻结判据原样保留,dpi200 按其记成本不及格、本轮不上(ratio_1_2 得 1.44 已过门,合并不受影响);若将来单独立项 dpi200,需以新立项的判据定义重新验收,不在本 spike 内沿用。
3. **jiaocai 类稳定性探针:批准,不阻塞合并**——独立小探针:对 jiaocai 类边界页试相邻扰动(ratio 2/3、ratio+采样组合、rung 顺序变体),目标是把"掷骰救援"变成确定性救援;单独立项,不在本 spike 范围。
4. **默认配置(sidecar-on)全量补测:批准,合并前执行**——补测链 `D:/t/o3esc/s4d-chain.log` 运行中;对比基线 = t4-on 证据链 91.72,重点验证 ratio rung 与 SLANet 救援在默认路径下的共存(互不抢戏、无互相回吐)。
5. **退化语料门重定界:批准(2026-12-08 用户裁定,决策①原则延伸)**——非退化页验收从"md 逐字节一致"改为"质量稳定且无内容回吐"。依据:213 页对账中 209 页逐字节一致;仅有的 2 页字节差(BostonGlobe_033、page-49746735)均为双非退化边界页,改后内容严格改善(2903B 残缺 → 14995B 完整;TEDS 0.22 → 0.855),与 G0′ 同源的 GPU 字节漂移现象。字节一致性继续作为普通页证据保留(金集 30/30 仍逐字节)。台账证据:spike-assets/o3-escape-spike-blk4-degeneration-ledger.json(+raw)。
