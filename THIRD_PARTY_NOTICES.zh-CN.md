# 第三方声明

本文件记录了 OCR-CLI（`ocrx`）使用或分发的第三方软件、模型和二进制制品。本文件旨在提供归属信息和发布审查参考。每个组件均受其各自的许可和上游条款约束。

OCR-CLI 源代码拟按 Apache License, Version 2.0 分发。该许可仅适用于 OCR-CLI 源代码；不自动适用于模型权重、PDFium 二进制文件、Rust 依赖项或其他第三方制品。

## OvisOCR2

OCR-CLI 使用 OvisOCR2 作为受支持的 OCR 模型（v0.1 的初始默认；自 D-48 默认切换起作为低内存回退模型）。

- 原始模型：[ATH-MaaS/OvisOCR2](https://huggingface.co/ATH-MaaS/OvisOCR2)
- 技术报告：[OvisOCR2 技术报告](https://arxiv.org/abs/2607.13639)
- 所选 GGUF 分发：[Abiray/OvisOCR2-GGUF](https://huggingface.co/Abiray/OvisOCR2-GGUF)
- 所选 GGUF 版本：`8a22290a0c42dbcf84739d6d4c2763f877494ae0`
- 项目清单：[`assets/manifests/ovisocr2/`](assets/manifests/ovisocr2/)
- 声明的模型许可：Apache License 2.0（`Apache-2.0`），由上游模型仓库在审查时声明。

GGUF 模型和 `mmproj` 文件不属于 OCR-CLI 源代码许可的范围。用户和分发者必须保留上游模型元数据，并遵守所使用具体模型版本的条款。除非已针对该发布版本审查了模型文件的来源、许可和再分发状态，否则不得随 OCR-CLI 发布版本一同再分发模型文件。

OvisOCR2 清单将 [Qwen/Qwen3.5-0.8B](https://huggingface.co/Qwen/Qwen3.5-0.8B) 标识为其基础模型谱系。再分发前，请核对确切模型版本对应的模型卡和条款。

## OvisOCR3

自 D-48 默认切换起，OCR-CLI 使用 OvisOCR3 作为默认支持的 OCR 模型（全集基准 Overall 90.87 对比 88.45）。

- 原始模型：[ATH-MaaS/OvisOCR3](https://huggingface.co/ATH-MaaS/OvisOCR3)
- 技术报告：[OvisOCR3 技术报告](https://arxiv.org/abs/2610.33066)
- 所选 GGUF 分发（社区转换）：[michalland/OvisOCR3-GGUF](https://huggingface.co/michalland/OvisOCR3-GGUF)
- 所选 GGUF 版本：`7be644a312005c3a55e2c826aee985a5c93d06b2`
- 声明的模型许可：Apache License 2.0（`Apache-2.0`），以评审时上游模型仓库的声明为准。
- 来源说明：上游官方仅发布 Transformers/Safetensors 权重；清单所固定的 GGUF 文件（含 F16 `mmproj` 投影器）是对该上游的社区转换，冻结时已按 SHA-256 校验。选型过程中评估并记录了灾备社区仓库（`prithivMLmods/ATH-MaaS-OvisOCR3-GGUF`），但清单不使用它。

GGUF 模型和 `mmproj` 文件不属于 OCR-CLI 源代码许可的范围。用户和分发者必须保留上游模型元数据，并遵守所使用具体模型版本的条款。除非已针对该发布版本审查了模型文件的来源、许可和再分发状态，否则不得随 OCR-CLI 发布版本一同再分发模型文件。

OvisOCR3 清单将 [Qwen/Qwen3.5-0.8B](https://huggingface.co/Qwen/Qwen3.5-0.8B) 标识为其基础模型谱系。再分发前，请核对确切模型版本对应的模型卡和条款。

## PaddleOCR-VL

OCR-CLI 使用 PaddleOCR-VL 作为受支持的 OCR 模型（与 Ovis 家族并列；不改变默认模型）。

- 原始模型：[PaddlePaddle/PaddleOCR-VL](https://huggingface.co/PaddlePaddle/PaddleOCR-VL)
- 选定的 GGUF 分发（官方转换）：[PaddlePaddle/PaddleOCR-VL-1.8-GGUF](https://huggingface.co/PaddlePaddle/PaddleOCR-VL-1.8-GGUF)
- 选定的 GGUF revision：`160d75aebaf1c56c6bd3b8b195e14d2a2b9b52a2`
- 声明的模型许可：Apache License 2.0（`Apache-2.0`），以评审时上游模型仓库的声明为准。
- 来源说明：钉版的 GGUF 文件（含配套 `mmproj` 投影器）由 PaddlePaddle 上游组织自行发布——本供应链中不存在第三方转换环节。manifest 在冻结时以 SHA-256 钉定两个文件。

GGUF 模型与 `mmproj` 文件不属于 OCR-CLI 源代码许可的一部分。用户与分发者必须保留上游模型元数据，并遵守所用确切模型 revision 的条款。除非已对该次发布审阅其来源、许可与再分发状态，否则模型文件不得随 OCR-CLI 发布物再分发。

## PaddleX（移植源码）

PaddleOCR-VL 集成的区域原生页面流水线以 Rust 复现了 PaddleX（该模型所针对的推理框架）的部分代码，而不是依赖它。移植文件保留了上游的版权与许可头。

- 项目：[PaddlePaddle/PaddleX](https://github.com/PaddlePaddle/PaddleX)
- 源文件：按下面的移植条目逐一列出（均在上游仓库的 `paddlex/inference/` 下）
- 钉定提交：`2528f22`
- 版权：(c) 2024 PaddlePaddle Authors
- 许可：Apache License 2.0（`Apache-2.0`）；见该提交下的上游 [`LICENSE`](https://github.com/PaddlePaddle/PaddleX/blob/2528f22/LICENSE)。该提交没有 `NOTICE` 文件，版权声明即源文件头。
- 移植代码：
  - [`src/ocrx-otsl/src/official.rs`](src/ocrx-otsl/src/official.rs)：`convert_otsl_to_html` 及其辅助函数 `otsl_pad_to_sqr_v2`、`otsl_extract_tokens_and_text`、`otsl_parse_texts`、`export_to_html`，由 Python 译为 Rust。与上游的差异列在该文件顶部；在全部 104 张验证表上输出与上游一致。
  - [`src/ocrx-layout/src/postprocess.rs`](src/ocrx-layout/src/postprocess.rs)：版面后处理链（按分数排序的 NMS，同类与跨类两个 IoU 阈值；页级 image 剔除；大类合并；重叠过滤）与阅读序解码（去环、连通分量、带投票的拓扑排序），来自 [`paddlex/inference/models/layout_analysis/processors.py`](https://github.com/PaddlePaddle/PaddleX/blob/2528f22/paddlex/inference/models/layout_analysis/processors.py)（`DetPostProcess`）、[`paddlex/inference/pipelines/paddleocr_vl/utils.py`](https://github.com/PaddlePaddle/PaddleX/blob/2528f22/paddlex/inference/pipelines/paddleocr_vl/utils.py)（`filter_overlap_boxes`）与 [`paddlex/inference/pipelines/layout_parsing/utils.py`](https://github.com/PaddlePaddle/PaddleX/blob/2528f22/paddlex/inference/pipelines/layout_parsing/utils.py)（`compute_reading_order`），经确定验收数字的模拟脚本转写。差异：多边形按凸四边形处理（用 Sutherland–Hodgman 裁剪代替 shapely），过滤几何在保留到 0.1 像素的坐标上计算，运算用 `f64`。Rust 移植在 240 个基准页面上逐阶段复现转写结果，阅读序在 60 页上一致。
  - [`src/ocrx-scan/src/pipeline/truncation.rs`](src/ocrx-scan/src/pipeline/truncation.rs)：`truncate_repetitive_content` 及其辅助函数 `find_shortest_repeating_substring`、`find_repeating_suffix`，由同一份 `paddleocr_vl/utils.py` 译为 Rust；[`src/ocrx-scan/src/pipeline/assemble.rs`](src/ocrx-scan/src/pipeline/assemble.rs) 含该流水线的定界符归一化（`normalize_delimiters`）。行为不变，长度与上游一样按字符计。

OCR-CLI 源代码同样按 Apache License 2.0 分发，因此移植代码保留上游许可并附带本声明。

## llama.cpp 与 libmtmd

OCR-CLI 通过 Rust 绑定使用 llama.cpp 进行本地推理，并使用 llama.cpp 的多模态/MTMD 功能处理文档图像和多模态投影器。

- 项目：[ggml-org/llama.cpp](https://github.com/ggml-org/llama.cpp)
- 多模态文档：[libmtmd / MTMD 文档](https://github.com/ggml-org/llama.cpp/blob/master/tools/mtmd/README.md)
- 许可：请参阅上游 [llama.cpp `LICENSE`](https://github.com/ggml-org/llama.cpp/blob/master/LICENSE)
- 其他上游声明：请参阅上游 [`licenses/`](https://github.com/ggml-org/llama.cpp/tree/master/licenses) 目录

在发布生产版本二进制文件之前，必须在发布清单中记录确切的 llama.cpp 版本和 Rust 绑定版本。当前 Cargo 版本在 [`src/ocrx-runtime/Cargo.toml`](src/ocrx-runtime/Cargo.toml) 中声明。

## PDFium

OCR-CLI 通过 [`pdfium-render`](https://crates.io/crates/pdfium-render) Rust crate 使用 PDFium 进行 PDF 渲染。部分 macOS 发布归档文件可能包含 `libpdfium.dylib` 二进制文件。

- 项目：[Chromium PDFium](https://github.com/chromium/pdfium)
- 许可：[PDFium `LICENSE`](https://pdfium.googlesource.com/pdfium/+/refs/heads/chromium/2028/LICENSE)
- Chromium 第三方许可指南：[Chromium 开源许可证](https://www.chromium.org/chromium-projects/)
- Rust 封装：[`pdfium-render`](https://github.com/ajrcarey/pdfium-render)（crate 版本 `0.9.3`）
- 已记录的二进制打包来源：[`bblanchon/pdfium-binaries`](https://github.com/bblanchon/pdfium-binaries)；仓库中的 macOS 基线记录了 `chromium/7961` arm64 工件，Windows 打包文档也记录了同一来源项目。每次发布均须确认实际使用的工件及其附带声明。

再分发 PDFium 时，必须在源码和二进制分发中保留适用的版权声明、许可条件和免责声明。由于 PDFium 与 Chromium 依赖树相关联，包含 `libpdfium.dylib` 的发布版本必须附带适用于该 PDFium 构建版本和修订版的所有声明。二进制文件的修订版本和 SHA-256 必须记录在发布制品中。

## Rust 依赖项

OCR-CLI 使用 Cargo 构建。直接依赖项在工作区和 crate 清单中声明，包括：

- [`image`](https://crates.io/crates/image)
- [`ctrlc`](https://crates.io/crates/ctrlc)
- [`pdfium-render`](https://github.com/ajrcarey/pdfium-render)
- [`llama-cpp-2`](https://crates.io/crates/llama-cpp-2)
- [`llama-cpp-sys-2`](https://crates.io/crates/llama-cpp-sys-2)

每个 crate 及其传递依赖项均保留各自的许可条款。构建的权威依赖版本锁定在 [`Cargo.lock`](Cargo.lock) 中。本列表并非完整依赖清单。发布流程必须生成或审查完整的 Cargo 依赖项许可清单（包括传递依赖项），并将该清单随发布制品一并提供。

## 发布检查清单

发布二进制文件或归档文件之前，维护者应核实发布版本包含或链接了以下内容：

1. OCR-CLI 源代码的完整 Apache License 2.0 许可文本。
2. 确切的 OvisOCR2 和 GGUF 模型卡、版本、哈希值和许可元数据。
3. 确切的 llama.cpp 版本及适用的上游 `LICENSE` 和 `licenses/` 声明。
4. 确切的 PDFium 版本、二进制哈希值、许可以及 Chromium/PDFium 第三方声明（当包含 PDFium 二进制文件时）。
5. Cargo 依赖项及其传递依赖项的完整许可清单。
6. 所选发布二进制文件、模型、投影器或打包制品所要求的任何其他声明。

本文件中的链接是对上游材料的引用，不能替代法律上必须随再分发二进制文件一同提供的许可文本或声明。每次发布特有的声明包必须针对该次发布中实际交付的文件进行审查。
