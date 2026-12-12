<div align="center">
  <img src="assets/poster/ocrx-poster-1280x640.png" alt="ocrx — Agent 原生、本地优先 OCR" width="830" />
</div>

# OCR-CLI（`ocrx`）

[![CI](https://github.com/SpaceHuang/OCR-CLI/actions/workflows/ci.yml/badge.svg)](https://github.com/SpaceHuang/OCR-CLI/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/SpaceHuang/OCR-CLI)](https://github.com/SpaceHuang/OCR-CLI/releases)

简体中文 | [English](README.md)

**Agent 原生、本地优先的 OCR CLI。** 对它说一句话，整批 PDF 变成带公式、表格、插图的 Markdown——单二进制零环境，文档不出机，OmniDocBench 全量集 90+ 分，GPU 提速 9.6×。

**一句话交给 Agent · 整批无人值守 · 文档不出机 · 省 Token · 90+ 分实测 · 9.6× 提速 · 单二进制 · Apache-2.0**

> **状态：开发预览版**
>
> v0.1 目前正在 macOS arm64 与 Windows x64（CPU，含可选的 Vulkan GPU 构建）上进行验证。运行时打包、长文档资源行为以及最终发布许可文件仍在冻结确认中。详见[状态与限制](#状态与限制)。

## 为什么是 Agent 原生

**Agent 原生（agent-native），不是 agent-friendly**：机器契约是第一接口，人类负责监督。这不是口号——它体现在四个设计决策上：

1. **契约先行。** 用 `--report json` 显式选择后，`stdout` 只承载最终 JSON（单输入 = `result.json`，多输入 = `scan-summary.json`），进度与文档边界走 `stderr`；JSON 模式的错误对象单输入走 stdout、多输入走 stderr；退出码有完整语义（`10` = 部分完成、`130` = 可续扫取消）；错误是结构化对象（`code`、`kind`、`message`、`cause`、`suggestion`）。
2. **失败自恢复。** 逐页 checkpoint 断点续扫；部分完成的文档带着可审计的产物继续存在；换模型、换参数都不会误用旧检查点。
3. **零配置装配，供应链可审计。** 首次扫描自动安装推荐配置档——固定 revision、SHA-256 校验、Apache-2.0；`--offline` 禁止一切下载；显式同意门用于自定义模型安装与 DSH 插件的模型装配。
4. **人工复核有钩子。** 不完整页面在 `document.md` 里带可见的 `⚠️ ocrx` 标记，`result.json` 逐页计数退化与截断——agent 干活，人守关键关口。

Agent 原生之外，它同时是：

- **文档不出机。** 你的文档被送到哪里？——哪里都不去。渲染、识别、写盘全在一台机器上；顺带省 Token：agent 读的是 Markdown 文本而不是页面图片，成本差一个数量级。
- **单二进制零环境。** 一个可执行文件拷走就用——不装 Python、不装 conda、不装 CUDA 工具链；可选的表格重读引擎是独立 sidecar，不配置就自动跳过，扫描照常出结果。
- **模型随心换。** 内置双模型按内存自动选型、自动安装；自有 GGUF 一份清单即接入（见[自定义模型](#自定义模型用户清单v01)）。
- **开源可审计。** Apache-2.0；模型权重 pin revision + SHA-256；基准冻结 manifest 全部可复现。

## 快速开始

### 路径一：交给 Agent（推荐）

**DSH（DeepSeek Harness）用户**——唯一必须的手工步骤是装插件：

```bash
dsh plugin --profile <name> add @ocrx/dsh
```

装完直接对 Agent 说"把 xx.pdf 转成 Markdown"。工具 schema 自动进系统提示，模型缺失时 Agent 会在对话内征得你同意后补装并重试——零文档依赖，两轮对话内拿到第一份结果。

**其他 Agent 环境（Claude Code / Codex 等）**——安装随附的 Agent Skill：

```bash
ocrx skill install
```

Skill 固化了安全使用剧本：先 `ocrx doctor --report json`、绝对路径、数据不出机、最终产物人工复核；它从不下载模型文件。

### 路径二：人类直接用

```bash
# 自检：运行时、后端、模型环境。
ocrx doctor

# 扫描一个 PDF（首次使用自动安装推荐配置档）。
ocrx scan /absolute/path/to/input.pdf --non-interactive

# 批量：一条命令扫描多个 PDF，或某目录下全部 *.pdf。
ocrx scan doc-a.pdf doc-b.pdf ./more-pdfs/ --output-dir /absolute/output/root --non-interactive

# 恢复一次被中断的扫描。
ocrx scan /absolute/path/to/input.pdf --resume --non-interactive
```

脚本与自动化中请对输入和 `--output-dir` 用绝对路径，并保持 `--non-interactive`。从源码运行时，在命令前加 `cargo run -p ocrx --`。

## 质量与速度

得分与耗时来自 OmniDocBench v1.6 全量集（1,651 页），官方评测工具评分。

| 模型 × 后端 | Overall | 文本 | 公式 CDM | 表格 TEDS |
| --- | ---: | ---: | ---: | ---: |
| OvisOCR3 quality（默认模型，CUDA 后端实测） | **90.10** | 93.2 | 96.8 | 80.3 |
| OvisOCR3 quality（Vulkan 后端实测，质量上限） | 90.87 | 93.4 | 97.7 | 81.5 |
| OvisOCR2 balanced（回退模型，6-7 GiB 内存机器自动选用） | 88.45 | 92.8 | 94.3 | 78.3 |

速度：OmniDocBench v1.6 全量集（1,651 页）在 RTX 4090 D 24 GB（默认模型 `quality` 档）上：CUDA 后端实测约 **98 分钟**，Vulkan 约 110 分钟——约 3.5 秒/页端到端，含渲染与合并。这是最重的口径：全集每一页都是纯图片。有文字层的页面（原生数字 PDF）不走识别模型，直接读取文字内容——速度更快，而且是精确提取而非概率识别。Apple 芯片走 Metal；CPU 始终是保底基线。

复现与逐项明细：[benchmarks/omnidocbench](benchmarks/omnidocbench/)。

## Agent 契约

**Agent 契约（Agent Contract）是 ocrx 机器接口的正式名称**，与 CLI 参数同样受 v0.1 兼容门槛约束——下面这些行为不是实现细节，是可以依赖的接口。默认报告是一行人类可读摘要（`--report text`）；下面的机器契约需要显式 `--report json`。

**读 stdout，盯 stderr。** 单输入扫描加 `--report json` 时，stdout 恰好输出一个 JSON 对象——`result.json`。多输入扫描时，stdout 恰好输出一个 JSON 对象——聚合的 `scan-summary.json`，逐文档 JSON 落盘。JSON 模式下的错误也是结构化对象（`code`、`kind`、`message`、`cause`、`suggestion`），单输入走 stdout，多输入走 stderr。其余一切——包括 `--progress jsonl` 的行——都在 stderr。

**进度行**（`--progress jsonl`），每行一个 JSON 对象，输出到 stderr（CLI 会对进度输出做缓冲、在运行完成时写出——把它当作可解析的运行记录，而不是实时流）：

```text
{"schema_version":1,"event":"analyzing","page":null,"completed":12,"total":30}
{"schema_version":1,"event":"recognizing","page":3,"completed":418,"total":1024}
```

**退出码：**

| 退出码 | 含义 |
| --- | --- |
| `0` | 成功 |
| `2` | 用法错误（参数错误、多输入缺 `--output-dir`、页选择越界） |
| `3` | 输入/PDF 失败（PDF 缺失或无法读取） |
| `4` | 模型失败（模型准备或安装错误） |
| `5` | 离线/磁盘/结果写盘失败 |
| `6` | 运行时失败（请求的设备不可用、配置档推荐失败） |
| `9` | 输出策略拒绝（已有输出且未给 `--overwrite`/`--resume`） |
| `10` | 部分成功——部分页面失败、截断或退化；详见 `result.json` |
| `130` | 已取消（第一次 Ctrl-C 优雅退出；可用 `--resume` 续扫） |

多输入运行聚合为单一退出码：任一 `130` → `130`；任一其他硬失败 → `3`；否则任一 `10` → `10`；否则 `0`。逐文档结果见 `scan-summary.json`。

**部分结果必有标记，绝不静默。** 退化（重复循环）或截断的页面会计入 `result.json`（`pages.degenerated` / `pages.truncated`），并在 `document.md` 中以可见的 `⚠️ ocrx` 引用块内联标记——绝不要把它们当作最终内容呈现。退化页面永远不会从检查点复用；用 `--resume` 重跑时会自动重试。内置 Skill 还提供了分诊指引（例如：异常狭长的单页应切分后重扫，而不是反复重试）。

**续扫语义。** `--resume` 只复用检查点与兼容性身份匹配的页面：输入哈希、PDF 身份、模型/revision/配置档/运行时/adapter、以及 prompt 版本——任何一项变化都会重新处理。`--resume` 与 `--overwrite` 互斥。

## DSH 插件（DeepSeek Harness）

npm 包 [`@ocrx/dsh`](https://www.npmjs.com/package/@ocrx/dsh)——一条命令把 ocrx 装进 DSH：

```bash
dsh plugin --profile <name> add @ocrx/dsh
```

- 二进制随包分发（Windows x64 / macOS arm64），装完即用，不改配置文件；
- 贡献 `ocrx_scan` / `ocrx_doctor` / `ocrx_model` / `ocrx_model_install` 四个工具和 `/ocrx` slash 命令；
- 模型权重缺失时，Agent 在对话内征得你同意后才下载安装——同意机制由插件自身实现，不依赖平台审批；
- `ocrx_scan` 恒以禁止下载策略执行：静默下载在架构上不可能发生。

## 一次 scan 产出什么

每个被扫描的文档落在自己的输出目录中：

```text
<output-dir>/
├── document.md                   # 合并后的 Markdown；不完整页面带可见的 "⚠️ ocrx" 引用块标记
├── page-NNNN.md                  # 每页 Markdown
├── page-NNNN.checkpoint          # 逐页断点续扫检查点
├── page-NNNN.routing.json        # 逐页路由 sidecar（原生文本 vs OCR）
├── result.json                   # 机器可读结果，schema_version 3
└── images/
    ├── page-NNNN-figure-NNN.png  # 裁剪出的插图（始终保留）
    └── page-NNNN.png             # 整页渲染图（仅 --keep-pages 时保留）
```

`result.json` 记录了 Agent 需要的结果信息：`status`（`success` 或 `partial`）、解析后的模型身份（名称、配置档、revision、量化方式）、后端、`pages` 计数（total/completed/failed/truncated/degenerated）、`routing_counts`（原生文本 vs OCR 页数）、图像计数、`elapsed_ms`、`warnings` 以及逐页 `diagnostics`。

批量运行还会在输出根目录额外写一个聚合的 `scan-summary.json`，包含每个文档的 `input`、`output_dir`、`status` 与 `exit_code`。

## 安装

### 发布归档

从 [Releases](https://github.com/SpaceHuang/OCR-CLI/releases) 下载对应平台的归档并运行内置安装器：

- **macOS arm64**：归档内含 `ocrx` 二进制、Agent Skill、PDFium 库和校验和。
- **Windows x64**：`install.ps1` 安装 CPU 二进制（当前归档仅含 CPU 构建；GPU 变体另行打包——见 [GPU 加速](#gpu-加速windows-vulkan)）。

发布归档不包含模型权重——见[模型管理](#模型管理)。

### 从源码构建

```bash
cargo build --release -p ocrx
bash scripts/install.sh        # macOS；Windows 使用 scripts/install.ps1
```

开发检查：`cargo build --workspace && cargo test --workspace`，以及 [`scripts/`](scripts/) 下的专项检查脚本。

## 模型管理

模型文件体积大且为版本化产物，因此与二进制分开管理，并对照固定的 SHA-256 值校验（[`assets/manifests/`](assets/manifests/)）。通常无需手动操作：**首次扫描会自动安装推荐的配置档**，来源为固定的 Apache-2.0 资产。

```bash
ocrx model list                        # 已安装的配置档
ocrx model recommend --report json     # 本机应该跑什么（InstallPlan JSON）
ocrx model install balanced            # 安装指定配置档
ocrx model verify balanced             # 重新校验已下载的哈希
ocrx model remove balanced
```

权重缓存到 `<cache-root>/ocrx/models/<model>/<revision>/…`，可用 `OCRX_MODEL_CACHE` 环境变量覆盖。`--offline` 绝不下载：资产已安装时完全本地运行；资产缺失时直接失败，不会访问网络。

## 自定义模型（用户清单，v0.1）

**同架构、不同权重**的模型（社区量化档、Ovis 底座微调、离线转换产物）以纯数据方式注册——无需重新编译，且清单语言在结构上无法表达任何需要新代码才能运行的东西：

```bash
# 1. 复制模板并填入你的文件。
#    assets/manifests/custom-model-template/{remote,local}-manifest.example.json

# 2. 零副作用静态预检（逐项判定表）。
cargo run -p ocrx -- model check my-model.json                  # 远程 pin
cargo run -p ocrx -- model check my-model.json --assets ./gguf  # 本地文件

# 3a. 远程注册（下载发生在安装时，经同意门之后）。
cargo run -p ocrx -- model register my-model.json
# 3b. 本地导入（单事务：从文件实算哈希并固定（TOFU）、资产复制、零网络）。
cargo run -p ocrx -- model register my-model.json --assets ./gguf

# 4. 安装 + 使用（自定义安装永远要求同意：交互确认，或本次调用显式
#    --non-interactive --license-accepted）。
cargo run -p ocrx -- model install --model my-model balanced
cargo run -p ocrx -- scan paper.pdf --model my-model -o ./out
```

哈希一行命令：Windows `Get-FileHash -Algorithm SHA256 <file>` / macOS·Linux `shasum -a 256 <file>` / HuggingFace 文件行直接显示 sha256。`ocrx model list` 会在末尾追加已注册的自定义模型；`ocrx model unregister <id> [--force]` 移除注册（`--force` 连同所有 revision 目录一起删除）。批量注册是幂等的：`for m in models/*.json; do ocrx model register "$m"; done`。

约束：配置档来自冻结词表 {compact, balanced, quality, reference}；资产 URL 必须是纯 HTTPS（不允许 userinfo、查询串或片段）；必须 `.gguf` 后缀（后缀不等于格式证明——不支持的量化在加载时仍会失败）。自定义模型永远不会被解析为隐式默认或 `auto`——必须用 `--model` 显式选择。

## 扫描选项

```text
--output-dir <DIR>          将产物写入指定目录（多输入时必填）
--pages <SELECTION>         处理指定页面，如 1,3-5
--model <MODEL>             ovisocr3（默认）| ovisocr2
--model-profile <PROFILE>   auto|compact|balanced|quality|reference
--device <DEVICE>           auto|cpu|metal|cuda|vulkan
--pdf-mode <MODE>           auto|text|ocr —— 把有文本层的页面路由到原生提取
--report <FORMAT>           text|json
--progress <MODE>           auto|bar|plain|jsonl|off
--dpi <N>                   页面渲染分辨率（1-600，默认 300）
--password <VALUE>          加密 PDF 的密码
--offline                   绝不下载模型资产
--non-interactive           禁用交互式提示
--resume                    恢复被中断的扫描（与 --overwrite 互斥）
--overwrite                 允许覆盖已有输出
--keep-pages                保留整页渲染图
```

运行 `ocrx help scan` 查看完整列表，包括版面模型与表格重读等选项。

## 批量扫描

多个输入（或一个 PDF 目录）作为一次编排调用扫描：模型验证与加载只发生一次，每个文档保持各自的输出契约（逐文档输出目录、`document.md`、`result.json`、续扫与取消语义）。

```bash
ocrx scan doc-a.pdf doc-b.pdf ./more-pdfs/ --output-dir /absolute/output/root --non-interactive
```

多输入时 `--output-dir` 必填，并作为输出根目录：每个文档落在 `<root>/<stem>-<hash8>/`，其中 `hash8` 是规范化输入路径 SHA-256 的前 8 个十六进制位——结果是确定性的，下游工具可以预测路径。无法读取的文档会被上报并跳过，其余文档继续。单输入扫描保持历史行为（未指定 `--output-dir` 时输出到 `<input-dir>/<stem>-ocr`）。

## 模型、内存规则与配置档

通过 `--model` 支持两个模型：[OvisOCR3](https://huggingface.co/ATH-MaaS/OvisOCR3)（默认，`quality` 配置档，Q8_0——实际可获得的社区转换集；冻结表见发布说明）与 [OvisOCR2](https://huggingface.co/ATH-MaaS/OvisOCR2)（回退，含 `compact`、`balanced`、`quality`、`reference` 配置档）。

未显式指定 `--model` 时，按内存规则自动选择：`>= 8 GiB` 内存运行 OvisOCR3 quality，`6-7 GiB` 自动回退 OvisOCR2 balanced，`< 6 GiB` 报下限错误。显式指定 `--model` 时按用户选择执行，不做跨模型替换。v0.1 不声称支持 HunyuanOCR 或其他模型系列。

### 配置档选择

配置档之间的质量差异很小——选档是速度和显存决策，不是质量决策：内存装得下就选 `balanced`（推荐默认），预算紧张选 `compact`。默认的 `auto` 按内存规则自动选；想锁定某一档时显式传 `--model-profile balanced`。

## GPU 加速（Windows Vulkan）

Windows 构建默认以 CPU 为基线——当前发布归档只随附 CPU 构建，GPU 变体是构建/打包可选件：

```bash
# 构建 Vulkan 变体（需要 VULKAN_SDK，且 Bin/glslc.exe 在 PATH 上）。
cargo build --release -p ocrx --features vulkan
ocrx scan input.pdf --device vulkan --non-interactive

# 把 CPU 二进制与 GPU 变体打包进同一个归档。Vulkan 在只装驱动的机器上即可运行；
# CUDA 构建额外导入 CUDA Toolkit 运行时（cudart64_12.dll / cublas64_12.dll——
# 属于 Toolkit 而非驱动），只装驱动的机器需要随包附带这些 DLL。
powershell -File scripts/package-windows-x64.ps1 -GpuPackages vulkan,cuda
```

归档携带 GPU 变体时，`install.ps1` 会先做启动验证，通过才晋升为默认 `ocrx.exe`（CPU 构建保留为 `ocrx-cpu.exe`）；启动失败回落 CPU。`--device auto` 按 metal > cuda > vulkan > cpu 的优先级自动选后端。实测（30 页 OvisOCR2 门槛集，RTX 4090 D）：Vulkan 吞吐约为 CPU 的 9.6 倍，输出与 CPU 逐页一致（平均文本相似度 0.9999，最低 0.9974）。CUDA 构建在当前运行时与默认模型上比 Vulkan 端到端快 11–15%（全量集 90.10 对 90.87），但其 CUDA 运行时依赖意味着只装驱动的机器会回落 CPU——CUDA 分发需要先把运行时 DLL 随包附带，打包工作尚未完成。

## 状态与限制

本仓库尚未发布正式的生产版本，发布前的验证仍在进行中，请勿将其视为生产就绪软件。当前范围有意收窄：两个内置模型，macOS arm64 与 Windows x64 打包；接口行为以本 README 与 `ocrx help` 为准。

OCR 输出是概率性的，可能包含不正确或不完整的文本、公式、表格、阅读顺序或视觉区域坐标。重要文档的结果必须经过人工复核。请勿将 OCR-CLI 作为法律、财务、医疗、合规或归档决策的唯一依据。

PDF 的复杂性可能影响内存使用和运行时间。加密 PDF、格式异常的 PDF、异常页面尺寸以及非常长的文档可能需要额外验证。本项目目前不承诺对每种实际 PDF 都有稳定的资源上限。OvisOCR2 官方模型卡也指出，尽管有过滤和质量保证流程，解析错误仍可能发生——模型特定的局限性请参阅 [OvisOCR2 模型卡](https://huggingface.co/ATH-MaaS/OvisOCR2)。

## 模型来源与许可

OCR-CLI 的发布归档文件中不包含模型权重。当前清单标识了以下模型资产：

| 资产 | 来源与版本 | 许可/状态 |
| --- | --- | --- |
| OvisOCR2 基础模型 | [ATH-MaaS/OvisOCR2](https://huggingface.co/ATH-MaaS/OvisOCR2) | 模型卡声明为 Apache-2.0 |
| GGUF 量化版本 | [Abiray/OvisOCR2-GGUF](https://huggingface.co/Abiray/OvisOCR2-GGUF)，版本 `8a22290a0c42dbcf84739d6d4c2763f877494ae0` | 模型仓库声明为 Apache-2.0；再分发前请核实上游条款 |
| 多模态投影器 | 来自所选 GGUF 仓库的 `mmproj-F16.gguf` | 必须与其来源和许可元数据一同保留 |
| 基础模型谱系 | [Qwen/Qwen3.5-0.8B](https://huggingface.co/Qwen/Qwen3.5-0.8B) | 请参阅适用的上游模型卡和许可 |

机器可读的清单（包括配置档大小、源 URL 和 SHA-256 值）存放在 [`assets/manifests/ovisocr2/`](assets/manifests/ovisocr2/) 中。模型许可与 OCR-CLI 源代码许可相互独立。用户和分发者需自行遵守其下载或再分发的每个模型文件所适用的条款。

## PDFium 与运行时依赖

OCR-CLI 使用了以下重要的上游组件：

- [PDFium](https://github.com/chromium/pdfium)，通过 [`pdfium-render`](https://github.com/ajrcarey/pdfium-render) Rust 封装访问，用于 PDF 渲染。已记录的 macOS/Windows 打包基线使用基于 Chromium PDFium 的社区构建二进制，来自 [`bblanchon/pdfium-binaries`](https://github.com/bblanchon/pdfium-binaries)；确切的二进制版本与声明请查阅发布清单；
- [llama.cpp](https://github.com/ggml-org/llama.cpp) 及其[多模态/libmtmd 支持](https://github.com/ggml-org/llama.cpp/blob/master/tools/mtmd/README.md)，通过 Rust 绑定访问，用于本地多模态推理；
- [`Cargo.toml`](Cargo.toml) 和 [`Cargo.lock`](Cargo.lock) 中列出的 Rust 生态依赖。

当发布归档文件包含 `lib/libpdfium.dylib` 时，归档文件必须包含适用的 PDFium 和 Chromium 第三方声明。PDFium 的再分发要求保留相关版权声明、许可条件和免责声明。最终发布版本还必须附带完整的第三方许可清单；请在再分发前参阅仓库的发布检查清单。

## 致谢

OCR-CLI 的诞生离不开以下项目和贡献者：

- [ATH-MaaS/OvisOCR2](https://huggingface.co/ATH-MaaS/OvisOCR2) 以及 [OvisOCR2 技术报告](https://arxiv.org/abs/2607.13639)的作者；
- [Abiray/OvisOCR2-GGUF](https://huggingface.co/Abiray/OvisOCR2-GGUF)，提供了所选的 GGUF 量化和多模态投影器分发；
- [Qwen/Qwen3.5-0.8B](https://huggingface.co/Qwen/Qwen3.5-0.8B)，OvisOCR2 所识别的基础模型谱系；
- [llama.cpp](https://github.com/ggml-org/llama.cpp) 及其贡献者，提供本地推理和 libmtmd；
- [PDFium](https://github.com/chromium/pdfium)、Chromium 贡献者、[`pdfium-render`](https://github.com/ajrcarey/pdfium-render) 封装，以及 [`bblanchon/pdfium-binaries`](https://github.com/bblanchon/pdfium-binaries)——已记录打包基线所用的社区构建 PDFium 二进制；
- Rust 编译器、Cargo 以及项目依赖元数据中列出的开源 crate。

主要依赖链接与发布归属要求见 [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md)。该文件仅为摘要；二进制发布仍需附上完整且与版本对应的软件清单和适用声明。

如果您在学术工作中使用 OvisOCR2，请使用[官方模型卡](https://huggingface.co/ATH-MaaS/OvisOCR2#citation)提供的引用格式进行引用。

## 许可

OCR-CLI 源代码拟按 Apache License, Version 2.0 分发，如 Rust 工作区元数据中所声明。主要第三方组件和发布审查清单记录在 [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) 中。在公开发布之前，仓库仍须包含完整的 Apache-2.0 许可文本以及针对该发布的第三方声明审查。

模型权重、PDFium 二进制文件、llama.cpp 衍生组件以及其他依赖项可能受单独的许可和声明约束。请参阅上游来源以及最终发布版的第三方归属文件，了解各组件适用的条款。

## 更多文档

- [Agent Skill 定义](assets/skills/ocrx/SKILL.md)
- [DSH 插件（npm @ocrx/dsh）](https://www.npmjs.com/package/@ocrx/dsh)

实现计划和内部开发笔记保留在仓库中供贡献者使用，但不属于最终用户文档的组成部分。
