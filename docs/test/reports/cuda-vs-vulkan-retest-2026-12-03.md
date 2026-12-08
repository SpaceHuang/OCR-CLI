# CUDA vs Vulkan 复测报告（2026-12-03）

**结论：结论反转。** 在当前运行时（llama.cpp wrapper/sys 0.1.161）与当前默认模型（OvisOCR3
quality Q8_0）上，CUDA 端到端比 Vulkan **快约 15%**——2026-11-05 报告
（`llamacpp-cuda-vs-vulkan-bench-2026-11-05.md`）的"集成慢 7.8%、NO-GO"结论**不再成立**。

## 1. 实验设计

| 项 | 值 |
|---|---|
| 机器 | Windows x64，RTX 4090 D 24 GB |
| 两个二进制 | 同一 HEAD `80c2eceda` worktree（`D:\ocrx-wt`）分别构建：`--features vulkan`（`b8a08b5b…`，CMake+VS 生成器）与 `--features cuda`（vcvars64 + CUDA 12.4 + Ninja + `CARGO_TARGET_DIR=D:\ocrx-tgt-cuda`，18m30s） |
| 输入 | 金集 30 页 composite，sha256 `5d7adf7d9c62f698…`（与 11-05 报告同一输入文件，`assets/regression/ovisocr2-draft-v1/inputs/source.pdf`） |
| 命令 | `ocrx scan <gold> -o <dir> --model ovisocr3 --model-profile quality --device <vulkan\|cuda> --dpi 300 --non-interactive --progress off --log-level warn` |
| 遍数 | 每后端 2 遍（run1 含预热；稳态取 run2） |
| 数据目录 | `D:\ocrx-ab\`（vk-r1/r2、cu-r1/r2；stdout 为文本报告，result.json 在产物目录内） |

## 2. 结果

| 遍 | Vulkan 墙钟 | CUDA 墙钟 | 页况（双方相同） |
|---|---:|---:|---|
| run1 | 61.2 s | 50.0 s | 30/30，0 失败/截断/退化 |
| run2（稳态） | 57.5 s | **48.9 s** | 30/30，0 失败/截断/退化 |

- **稳态 CUDA 快 15.0%**（48.9 vs 57.5 s）。
- 跨后端输出相似度 0.9984（difflib 全文口径，document.md 23,700 vs 23,653 字符）——实质等价；正式质量等价判定仍需官方评分口径（未在本轮执行）。
- `OCRX_GPU_REPORT=1` 遥测本轮未采集到 tok/s / VRAM（gpu-resource.json 为空对象）——墙钟为判定口径。

## 3. 与 2026-11-05 报告的差异归因

| 因素 | 11-05 | 本轮 |
|---|---|---|
| llama.cpp | wrapper/sys 0.1.152（rev 9e3b928） | **0.1.161**（冻结 pin） |
| 模型 | OvisOCR2 reference（F16） | **OvisOCR3 quality（Q8_0，当前默认）** |
| 集成结果 | CUDA −7.8%（NO-GO） | **CUDA +15.0%** |

当时报告自认矛盾未解（隔离批解码 CUDA +13% vs 集成 −7.8%，host 同步开销为归因方向）。九个版本的 llama.cpp 演进（含 GDN kernel 路径）足以翻转集成结果。本轮不再复现 graph 判别实验（`GGML_CUDA_DISABLE_GRAPHS=1` 对照）——旧结论已失效，新结论以墙钟直接判定。

## 4. W4.3 发布链路闭合（同日执行）

| 环节 | 结果 |
|---|---|
| 打包 | PASS — `package-windows-x64.ps1 -GpuPackages cuda`：归档含 CPU 基线 + `ocrx-cuda.exe` + pdfium.dll + CRT DLL + 完整许可 + SHA256SUMS（archive sha256 `7a655508…`） |
| 安装 | PASS — `install.ps1`：SHA256SUMS 全量校验、GPU 探测 cuda、`ocrx-cuda.exe` 启动验证后晋升为 `ocrx.exe`、CPU 保留为 `ocrx-cpu.exe`、5 个外来 bin 文件保留 |
| 冒烟 | PASS — 已装二进制 version 0.2.0 / doctor backend=Cuda / 金集扫描 success 30/30 |
| 质量门禁 | 完成 — CUDA 后端全量集官方评分（§5） |

过程问题记录（执行中解决）：① 打包 target 目录复用运行中的扫描二进制 → os error 5 文件锁（改独立目录）；② worktree 缺 gitignore 的 vendor pdfium（指向主树 dll）；③ **打包脚本归档版本探测写死 0.1.0（实际 0.2.0）——发布前需修**。

## 5. CUDA 后端全量集质量（W4.3 质量门禁）

| 后端 | Overall (all) | en | zh | 墙钟 | 页况 |
|---|---:|---:|---:|---:|---|
| Vulkan（`manifest-o3-full-rerun.json`） | **90.87** | 89.93 | 90.42 | 109.7 min | 1592 成功 / 59 partial / 12 空预测 |
| CUDA（`manifest-o3-full-cuda.json`） | 90.10 | 88.20 | 90.26 | **97.6 min** | 1589 成功 / 62 partial / 15 空预测 |

en 切分承载主要落差（−1.73——英文公式/表格对后端 kernel 差异最敏感）；zh 基本持平（−0.16）。

## 6. 判定

1. **权衡，而非等价**：CUDA 买 11% 墙钟、付 0.77 分 Overall（en −1.73）。晋升哪个变体是产品决策：质量优先 → Vulkan 晋升（现状）；速度优先 → CUDA 晋升（install.ps1 现行顺序即为 CUDA 优先）。
2. **发布构成待定**：归档当前只带 Vulkan。双变体进归档 + 维持 Vulkan 晋升的话，需把 cuda 机器的变体顺序改为 vulkan 优先；接受 CUDA 晋升则 install.ps1 现行顺序即可。
3. README CUDA 表述已按 §5 数据定稿（快 11–15% / 90.10 vs 90.87 / 归档目前仅 Vulkan）。
4. **决策（2026-12-03，速度优先）：采纳 CUDA 晋升**——install.ps1 现行顺序维持（cuda 机器先试 cuda）；发布归档构成定为 Vulkan + CUDA 双变体；README 头条得分归属改 90.10（默认配置）、速度行改 98 分钟（Vulkan 90.87 / 110 分钟保留为质量上限选项，表中列明）。

## 7. 表格救援合并后的复测（2026-12-04）

main 推进到 `51079499`（PR #26 `fix/m43-table-rescue-review` + PR #25 + M4.3 review 修复）后重跑双后端全量（artifacts：`scans/o3-cuda-tr`、`scans/o3-vulkan-tr`、`reports/o3-*-tr_quick_match_*`）：

| 后端 | Overall | 墙钟 | 页况 | 与合并前（80c2eceda）对比 |
|---|---:|---:|---|---|
| CUDA | 90.1025 | 93.7 min | 1589 成功 / 62 partial | 分数**逐位一致**；墙钟 −4 min（环境方差） |
| Vulkan | 90.8698 | 110.7 min | 1592 成功 / 59 partial | 分数**逐位一致**；+1 min（方差内） |

**解读**：本轮合并的是 M4.3 review 加固（regions 缓存校验、原子写、worker-death 边界、退化续扫分类）——表格救援的激活路径需要表格结构重读 sidecar（Python + PaddleOCR），裸装默认配置下 best-effort 关闭，故对基准零影响。金集 A/B 的 ±4% 波动为小样本抖动（全量口径 CUDA 反而快 4 分钟）。本轮同时充当"表格救援合并无回归"的回归验证。

**结论：§5 全部已发布数字维持成立，README 无需改动。**

**开放项（产品决策）**：sidecar-enabled（表格救援激活）口径的全量跑未执行。当前 README 数字 = 裸装默认配置口径；若要声明救援增益，需配置 `OCRX_TABLE_ENGINE_CMD` 后另跑一轮并采用双口径表述。

## 8. Sidecar-enabled（表格救援激活）全量跑（2026-12-04）

**结论：救援完整激活、零采纳、分数逐位一致、墙钟 +76 分钟——README 维持裸装单口径。**

| 项 | 裸装（§5） | sidecar-enabled |
|---|---:|---:|
| Overall | 90.1025 | **90.1025（逐位一致）** |
| 全量墙钟 | 93.7 min | 170 min（+76） |
| 表格重读 | 0 | 140 次 |
| 采纳替换 | — | **0** |

解读：compare-keep 门禁全部拒绝采纳——OvisOCR3 quality 自身表格质量（TEDS 0.80）已无弱表可救（M4.2 的 +0.22 收益对象是 OvisOCR2 时代的弱表带）。+76 分钟为 140 次重读的纯计算成本。救援的真实价值场景是真实世界坏表语料（OmniDocBench 的表不够坏）。

过程资产：sidecar 环境重建（paddlepaddle-gpu 3.3.1 cu126 + paddleocr 3.7.0 + paddlex 3.7.2 + pymupdf，独立 venv `D:\ocrx-paddle-venv`）；**顺带修复产品 bug**——pymupdf 把 MuPDF 库级报错写进 stdout 污染帧通道（任何带瑕疵对象的 PDF 都会触发），`layout_regions.py` 两处 import 后静音（已回流主树）；`requirements.txt` 补 `pymupdf`。
