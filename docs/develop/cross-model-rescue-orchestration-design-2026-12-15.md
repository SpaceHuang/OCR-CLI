# 跨模型救援编排（cross-model rescue）设计文档

日期：2026-12-15 ｜ 分支：`feat/paddleocr-vl` ｜ 状态：设计完成待实施
前置阅读：本文件自含背景与证据；关联机制见 `docs/develop/paddleocr-vl-integration-handoff-2026-12-10.md`（区域救援框架 v3/v4/v5）。

---

## 1. 背景与问题（自含）

产品内置三个 OCR 模型档：ovisocr3（默认）、ovisocr2、paddleocr-vl。每个档有自己的：
- **主解码**：整页一次 VLM 转写（冻结 prompt）；
- **失败信号**：`degenerated`（重复循环，解析器检出）/ `truncated`（顶满输出预算）/ `partial`（文档级汇总）/ 薄输出（<250 非空白字符，2026-12-12 新增的早停形态）；
- **梯次**：失败页的模型内重试（ovisocr3 = 采样优先 3 梯；paddleocr-vl = 单采样梯）；
- **区域救援**（v4/v5，`table_routing.rs`，2026-12-11 起对两档装备）：失败页用 PP-DocLayoutV4 检测的区域逐个重解码 + XY-cut 阅读序拼装，替换整页输出。

**残余问题**：即使如此，ovisocr3 档在其 91.77 的官方运行上仍有 **62 个 partial 页 + 28 个静默丢失页**（合计 90 页，损失质量 mass ≈ 56），集中在报纸多栏/表格密集这类最难版式。o3 自己的区域救援（同模型重解码）只能回收 +0.82（92.59）——**o3 的权重在这些页上的内容转写能力就是瓶颈**。

## 2. 证据（零成本代理实验，2026-12-14 已完成）

把 o3 的 71 个坏页交给 **paddleocr-vl v5 管线**（另一档，已实现救援）重扫，输出替换回 o3 全集预测，官方 quick_match 评测：

| | o3 基线 | +paddle 救援（代理） |
|---|---|---|
| Overall | 91.77 | **94.80（+3.03）** |
| text | 0.9319 | 0.9578 |
| reading | 0.8499 | 0.8692 |
| table TEDS | 0.8582 | 0.9142 |
| formula | 0.9629 | 0.9721 |

四项全升。**结论：这些页是"可救的"，但救它们的大脑必须是 paddle——o3 自己怎么重试/重解码都到不了。** 代理产物：`scans/paddleocr-vl-o3-rescue-proxy/`、`reports/o3-paddle-rescue-hybrid-all_*`（已提交）。

关键事实（后续设计的约束来源）：
- 两档的失败页高度重叠（报纸页两边一起倒）→ 失败清单可直接复用主扫的状态位；
- paddle 救援 71 页实测 **13.6 分钟**（4.8 页/分钟级）→ 成本与失败页数线性，极小；
- paddle 救援走它自己的表格任务标签，表格 TEDS +0.056（无需 SLANet）；
- 跨缓存运行注意事项：o3 模型在默认缓存（AppData），vl18 spike 缓存只有 paddle 资产；混跑需统一缓存根或复制（`pp-doclayout-v4-onnx` 131MB 已复制过）。

## 3. 方案：`--rescue-model <name>` 两阶段编排

### 3.1 语义

```
ocrx scan <inputs> -o <root> --model ovisocr3 --rescue-model paddleocr-vl
```

1. **Phase A（主扫）**：完全按现状执行（主模型 + 梯次 + 自身区域救援）。
2. **失败清单**：Phase A 合并后从 `scan-summary.json` 收集 `status != "success"` 的文档与页（同现失败信号，无新启发式）。
3. **Phase B（救援扫）**：以 `--model <rescue-model>` 对失败页集合再跑一次内部扫描（复用现有 `--pages`/子集扫描机制，独立输出子目录 `<root>/rescue-<rescue-model>/`）。 rescue 档自身的一切机制（含其区域救援）正常生效。
4. **合并（merge）**：把救援扫中 `success` 的页**页级替换**回主扫文档：
   - `page-NNNN.md` 内容替换 + `output_sha256` 重算；
   - checkpoint `status=Complete`、`truncated/degenerated=false`、新增 `rescued_by: "<model>@<rev>"` 字段（resume 识别用，见 3.4）；
   - `document.md` 重新合并（incomplete 标记随之消失）；
   - `result.json`/`scan-summary.json` 状态刷新；救援扫目录保留（审计）。
   - 替换仅接受 `success` 页；救援也失败的页保持主扫结果与 partial 状态（不回退、不静默）。
5. **退出码**：合并后重算（130 > 3 > 10 > 0 不变）；全救回则 exit 0。

### 3.2 资产与缓存

- rescue 档按现有 `--model` 解析链自取资产（安装/校验/下载不变）。
- **缓存根策略**：两阶段共用命令行给定的缓存根（默认缓存）。一次性迁移：把 `pp-doclayout-v4-onnx`（131MB）复制进默认缓存（已完成）；spike 缓存仅历史用途。
- rescue 档自身的 sidecar/环境变量（如 paddle 档无、o3 档 M4.2 需要）随各档现有语义；编排器不做额外注入。

### 3.3 身份与 resume（设计要点，易错处）

- 页级 checkpoint 新增可选字段 `rescued_by: { model, revision, profile }`——resume 分类器见到该字段且页面 Complete 即**跳过重处理**（救援身份不再参与校验；重扫该页 = 用户显式 `--overwrite`）。
- 文档级 compatibility 不混身份：主扫身份保持 o3；`rescued_by` 只在页级。这保证 resume 面最小改动且不破坏既有冻结测试。
- `--rescue-model` 与主模型相同的组合 = 无操作（拒绝并提示）。
- 取消/中断：Phase B 可取消（130 语义）；合并是纯文件操作原子按页进行，中断后 resume 从 Phase A 状态续。

### 3.4 CLI 面

- `--rescue-model <name>`（默认 off）；`--no-rescue-merge`（只扫不合，调试用）。
- JobSummary/scan-summary 新增：`rescue_pages_attempted / rescued / still_failed`。
- warnings：`rescue_attempted:<n>`、`rescued:<n>`、`rescue_still_failed:<n>`。

### 3.5 实施拆解（估时）

| 件 | 内容 | 量级 |
|---|---|---|
| O-1 | 失败清单收集器（scan-summary → stems/pages） | 小 |
| O-2 | 子扫描编排（内部调 scan 管线，rescue 档参数装配） | 中 |
| O-3 | 页级合并 + checkpoint 字段 + document 重合并 | 中 |
| O-4 | resume 分类器识别 `rescued_by` + 冻结测试更新 | 小 |
| O-5 | CLI 旗标 + 退出码重算 + JobSummary 字段 | 小 |
| O-6 | 验证链（见 §4） | — |

### 3.6 明确不做（本期）

- 不做多级救援链（rescue 的 rescue）；不做混合模型页内拼装；不做动态模型卸载/换装（Phase B 独立进程级初始化，接受二次模型加载 ~1-2 分钟）。

## 4. 验证计划（验收门）

- **G1 质量**：71 坏页端到端编排运行 → 合并 → 官方 all 评测 **≥ 92.0**。原设 94.5（= paddle 代理上限 94.80 − 0.3 折损），实测 92.59 未达——根因：Phase A 的 o3 原生区域救援已把 71 页中 70 页救回并清除失败标记，Phase B 无页可救（触发语义天花板，非 bug）。2026-12-16 评审决议：暂时接受 92.59 为本阶段结果，难版式双模型竞选立项为下一阶段。
  **2026-12-17 实弹演示（评审 R8BLK-2 验收）**：Phase A = o3 全量 `--table-routing off`（62 个梯次后仍退化的页以失败标记存活），Phase B = paddleocr-vl 对 62 个失败文档逐个子扫描——**attempted 62 / rescued 62 / still_failed 0，最终 exit 0**。合并产物重建预测，官方 all 重评 **Overall 94.353**（text edit 0.0464 / reading edit 0.1334 / table TEDS 0.9076 / formula CDM 0.9693）：较 o3 原生救援臂 92.591 **+1.76**，较 Phase A 等价基线 91.77 **+2.58**，距 paddle 代理上限 94.80 仅 0.45；table 分量 0.9076 较原生救援 0.8462 **+0.061**（验证了"+0.056 表格杠杆"的归因假设）。门槛 ≥92.0 **PASS**。审计：`reports/o3-g1-crossmodel-live-all_rescued_by_audit.json`（62/1651 页带 `paddleocr-vl@region-rescue-v1` 溯源，0 残留失败标记）；manifest `manifest-o3-g1-crossmodel-live.json`。
- **G2 状态机**：71 页 merge 后全部 `success`、exit 0、`document.md` 无 incomplete 标记；1 页救援失败场景（人为构造）→ 保持 partial、exit 10。**实弹 + 真实 CLI E2E 已覆盖**：全量编排 62/62 全救回 exit 0（`scan-summary rescue_pages_*` 三计数齐全）；故障注入混合场景（1 页救援成功 + 硬失败子扫描）保持 exit 10/partial/计数一致（`rescue_orchestration_e2e.rs`，2/2 通过）。
- **G3 resume**：合并后 resume 全跳过（0 重处理）；对 `rescued_by` 页 `--overwrite` 单页重扫正常。
- **G4 确定性**：同输入双跑 merge 产物逐字节一致。
- **G5 回归**：`--rescue-model` 缺省时全链与现状逐字节一致（off 路径零侵入）；全 workspace 测试绿、clippy 清零。

## 5. 风险与回滚

- 风险 1：页级合并破坏 checkpoint 完整性 → merge 走 ocrx-output 现有 commit 原语（atomic_write + 重算 sha），G3 把关。
- 风险 2：rescue 档资产缺失/加载失败 → Phase B 启动前可用性检查，失败降级为主扫结果 + warning（不改变退出语义）。
- 风险 3：混合缓存根 → 文档化一次性迁移（§3.2）；长期用默认缓存根。
- 回滚：`--rescue-model` 缺省即回滚；O-3 合并器独立模块，可整体摘除。

## 6. 预期收益（证据上限与保守地板）

- 上限 = 代理 +3.03（94.80）；地板 = 仅 62 个 partial 页按 paddle 斜率折算 ~+1.0。
- 产品意义：默认档报纸/表格密集类最难样本从"必然 partial"变为"可救回"，扫描退出语义显著改善。
