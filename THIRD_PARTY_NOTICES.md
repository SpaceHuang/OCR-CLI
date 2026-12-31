# Third-Party Notices

This file records the principal third-party software, model, and binary artifacts used or distributed by OCR-CLI (`ocrx`). It is provided for attribution and release review. Each component remains subject to its own license and upstream terms.

OCR-CLI source code is intended to be distributed under the Apache License, Version 2.0. That license applies to OCR-CLI source code only; it does not automatically apply to model weights, PDFium binaries, Rust dependencies, or other third-party artifacts.

## OvisOCR2

OCR-CLI uses OvisOCR2 as a supported OCR model (the v0.1 initial default; since the D-48 default switch it serves as the low-memory fallback model).

- Original model: [ATH-MaaS/OvisOCR2](https://huggingface.co/ATH-MaaS/OvisOCR2)
- Technical report: [OvisOCR2 Technical Report](https://arxiv.org/abs/2607.13639)
- Selected GGUF distribution: [Abiray/OvisOCR2-GGUF](https://huggingface.co/Abiray/OvisOCR2-GGUF)
- Selected GGUF revision: `8a22290a0c42dbcf84739d6d4c2763f877494ae0`
- Project manifest: [`assets/manifests/ovisocr2/`](assets/manifests/ovisocr2/)
- Declared model license: Apache License 2.0 (`Apache-2.0`), as declared by the upstream model repositories at the time of review.

The GGUF model and `mmproj` files are not part of the OCR-CLI source-code license. Users and distributors must retain the upstream model metadata and comply with the terms of the exact model revision being used. Model files must not be redistributed with an OCR-CLI release unless their provenance, license, and redistribution status have been reviewed for that release.

The OvisOCR2 manifest identifies [Qwen/Qwen3.5-0.8B](https://huggingface.co/Qwen/Qwen3.5-0.8B) as its base-model lineage. Verify the model card and terms for the exact model revision before redistribution.

## OvisOCR3

OCR-CLI uses OvisOCR3 as its default supported OCR model since the D-48 default switch (full-set benchmark Overall 90.87 vs 88.45).

- Original model: [ATH-MaaS/OvisOCR3](https://huggingface.co/ATH-MaaS/OvisOCR3)
- Technical report: [OvisOCR3 Technical Report](https://arxiv.org/abs/2610.33066)
- Selected GGUF distribution (community conversion): [michalland/OvisOCR3-GGUF](https://huggingface.co/michalland/OvisOCR3-GGUF)
- Selected GGUF revision: `7be644a312005c3a55e2c826aee985a5c93d06b2`
- Declared model license: Apache License 2.0 (`Apache-2.0`), as declared by the upstream model repositories at the time of review.
- Provenance note: the official upstream releases Transformers/Safetensors weights only; the pinned GGUF files (including the F16 `mmproj` projector) are a community conversion of that upstream, verified by SHA-256 at freeze time. A disaster-backup community repository (`prithivMLmods/ATH-MaaS-OvisOCR3-GGUF`) was evaluated and recorded during selection but is not used by the manifest.

The GGUF model and `mmproj` files are not part of the OCR-CLI source-code license. Users and distributors must retain the upstream model metadata and comply with the terms of the exact model revision being used. Model files must not be redistributed with an OCR-CLI release unless their provenance, license, and redistribution status have been reviewed for that release.

The OvisOCR3 manifest identifies [Qwen/Qwen3.5-0.8B](https://huggingface.co/Qwen/Qwen3.5-0.8B) as its base-model lineage. Verify the model card and terms for the exact model revision before redistribution.

## PaddleOCR-VL

OCR-CLI uses PaddleOCR-VL as a supported OCR model (added alongside the Ovis family; it does not change the default model).

- Original model: [PaddlePaddle/PaddleOCR-VL](https://huggingface.co/PaddlePaddle/PaddleOCR-VL)
- Selected GGUF distribution (official conversion): [PaddlePaddle/PaddleOCR-VL-1.8-GGUF](https://huggingface.co/PaddlePaddle/PaddleOCR-VL-1.8-GGUF)
- Selected GGUF revision: `160d75aebaf1c56c6bd3b8b195e14d2a2b9b52a2`
- Declared model license: Apache License 2.0 (`Apache-2.0`), as declared by the upstream model repository at the time of review.
- Provenance note: the pinned GGUF files (including the matching `mmproj` projector) are published by the PaddlePaddle upstream organization itself — there is no third-party conversion step in this supply chain. The manifest pins both files by SHA-256 at freeze time.

The GGUF model and `mmproj` files are not part of the OCR-CLI source-code license. Users and distributors must retain the upstream model metadata and comply with the terms of the exact model revision being used. Model files must not be redistributed with an OCR-CLI release unless their provenance, license, and redistribution status have been reviewed for that release.

## PaddleX (ported source)

The PaddleOCR-VL integration's region-native page pipeline reproduces parts of PaddleX — the inference framework the model is trained for — in Rust instead of depending on it. Ported files keep the upstream copyright and license header.

- Project: [PaddlePaddle/PaddleX](https://github.com/PaddlePaddle/PaddleX)
- Source files: named per ported item below (all under `paddlex/inference/` in the upstream repository)
- Pinned revision: `2528f22`
- Copyright: (c) 2024 PaddlePaddle Authors
- License: Apache License 2.0 (`Apache-2.0`); see the upstream [`LICENSE`](https://github.com/PaddlePaddle/PaddleX/blob/2528f22/LICENSE) at that revision. The revision carries no `NOTICE` file; the copyright notice is the source file header.
- Ported code:
  - [`src/ocrx-otsl/src/official.rs`](src/ocrx-otsl/src/official.rs): `convert_otsl_to_html` with its helpers `otsl_pad_to_sqr_v2`, `otsl_extract_tokens_and_text`, `otsl_parse_texts` and `export_to_html`, translated to Rust. The differences from upstream are listed at the top of that file; the output is identical to upstream on all 104 validation tables.
  - [`src/ocrx-layout/src/postprocess.rs`](src/ocrx-layout/src/postprocess.rs): the layout post-processing chain (score-ordered NMS with the same/cross-class IoU thresholds, the page-size image rule, the large-class merge, the overlap filter) and the reading-order decoding (cycle removal, connected components, the voted topological sort), from [`paddlex/inference/models/layout_analysis/processors.py`](https://github.com/PaddlePaddle/PaddleX/blob/2528f22/paddlex/inference/models/layout_analysis/processors.py) (`DetPostProcess`), [`paddlex/inference/pipelines/paddleocr_vl/utils.py`](https://github.com/PaddlePaddle/PaddleX/blob/2528f22/paddlex/inference/pipelines/paddleocr_vl/utils.py) (`filter_overlap_boxes`) and [`paddlex/inference/pipelines/layout_parsing/utils.py`](https://github.com/PaddlePaddle/PaddleX/blob/2528f22/paddlex/inference/pipelines/layout_parsing/utils.py) (`compute_reading_order`), transcribed through the simulation script that set the acceptance numbers. Differences: polygons are convex quads (Sutherland–Hodgman clipping instead of shapely), the filter geometry runs on tenth-pixel-rounded coordinates, and the arithmetic is `f64`. The Rust port reproduces the transcription on 240 benchmark pages stage by stage and the reading order on 60 pages.
  - [`src/ocrx-scan/src/pipeline/truncation.rs`](src/ocrx-scan/src/pipeline/truncation.rs): `truncate_repetitive_content` with its helpers `find_shortest_repeating_substring` and `find_repeating_suffix`, translated to Rust from the same `paddleocr_vl/utils.py`; [`src/ocrx-scan/src/pipeline/assemble.rs`](src/ocrx-scan/src/pipeline/assemble.rs) carries the pipeline's delimiter normalization (`normalize_delimiters`). Behavior is unchanged; lengths count characters as upstream does.

OCR-CLI source code is distributed under the same Apache License 2.0, so the ported code keeps its upstream license and this attribution.

## llama.cpp and libmtmd

OCR-CLI uses llama.cpp through Rust bindings for local inference and uses the llama.cpp multimodal/MTMD functionality to process document images and the multimodal projector.

- Project: [ggml-org/llama.cpp](https://github.com/ggml-org/llama.cpp)
- Multimodal documentation: [libmtmd / MTMD documentation](https://github.com/ggml-org/llama.cpp/blob/master/tools/mtmd/README.md)
- License: MIT; see the upstream [llama.cpp `LICENSE`](https://github.com/ggml-org/llama.cpp/blob/master/LICENSE)
- Pinned revision: `9e3b928fd8c9d14dbf15a8768b9fdd7e5c721d66` (embedded by `llama-cpp-sys-2`); the MIT license text of that revision is bundled in release archives under `licenses/llama.cpp/LICENSE`
- Additional upstream notices: see the upstream [`licenses/`](https://github.com/ggml-org/llama.cpp/tree/master/licenses) directory

The exact llama.cpp revision and the Rust binding revision must be recorded in the release manifest before publishing a production binary. The current Cargo versions are declared in [`src/ocrx-runtime/Cargo.toml`](src/ocrx-runtime/Cargo.toml).

## Microsoft Visual C++ runtime

Windows release archives ship the Microsoft Visual C++ 2022 redistributable runtime DLLs (`msvcp140.dll`, `vcruntime140.dll`, `vcruntime140_1.dll`) app-local in `bin/`, because the release binary links the dynamically loaded CRT through llama.cpp and a clean Windows machine may not have the redistributable installed.

- Copyright: Microsoft Corporation
- License: Microsoft Software License Terms for the Visual Studio 2022 VC++ Redistributable files; see the redistribution notice bundled at `licenses/ms-vc-runtime/README.txt`
- Source: copied from the locally installed Visual Studio 2022 Build Tools `VC\Redist\MSVC` directory at packaging time; the packaged hashes are recorded in the archive `SHA256SUMS`

## PDFium

OCR-CLI uses PDFium for PDF rendering through the [`pdfium-render`](https://crates.io/crates/pdfium-render) Rust crate. macOS release archives may contain a `libpdfium.dylib` binary; Windows release archives may contain a `pdfium.dll` binary.

- Project: [Chromium PDFium](https://github.com/chromium/pdfium)
- License: [PDFium `LICENSE`](https://pdfium.googlesource.com/pdfium/+/refs/heads/chromium/2028/LICENSE)
- Chromium third-party license guidance: [Chromium open-source licenses](https://www.chromium.org/chromium-projects/)
- Rust wrapper: [`pdfium-render`](https://github.com/ajrcarey/pdfium-render) (crate version `0.9.3`)
- Recorded binary packaging source: [`bblanchon/pdfium-binaries`](https://github.com/bblanchon/pdfium-binaries); the repository's macOS baseline records the `chromium/7961` arm64 artifact. Windows packaging documentation records the same source project. Confirm the exact artifact and its bundled notices for each release.

PDFium redistribution requires preserving the applicable copyright notices, license conditions, and disclaimers in source and binary distributions. Because PDFium is connected to the Chromium dependency tree, a release containing `libpdfium.dylib` must be accompanied by the complete notices applicable to the exact PDFium build and revision. The binary revision and SHA-256 must be recorded in the release artifacts.

## Rust dependencies

OCR-CLI is built with Cargo. Direct dependencies are declared in the workspace and crate manifests, including:

- [`image`](https://crates.io/crates/image)
- [`ctrlc`](https://crates.io/crates/ctrlc)
- [`pdfium-render`](https://github.com/ajrcarey/pdfium-render)
- [`llama-cpp-2`](https://crates.io/crates/llama-cpp-2)
- [`llama-cpp-sys-2`](https://crates.io/crates/llama-cpp-sys-2)

Each crate and its transitive dependencies retain their own license terms. The authoritative dependency versions for a build are pinned in [`Cargo.lock`](Cargo.lock). This list is not a complete dependency inventory. A release process must generate or review a complete Cargo dependency license inventory, including transitive dependencies, and include that inventory with the release artifacts.

## Release checklist

Before publishing a binary or archive, maintainers should verify that the release contains or links to:

1. The complete Apache License 2.0 text for OCR-CLI source code.
2. The exact OvisOCR2 and GGUF model cards, revisions, hashes, and license metadata.
3. The exact llama.cpp revision and the applicable upstream `LICENSE` and `licenses/` notices.
4. The exact PDFium revision, binary hash, license, and Chromium/PDFium third-party notices when a PDFium binary is included.
5. A complete license inventory for Cargo dependencies and their transitive dependencies.
6. Any additional notices required by the selected release binary, model, projector, or packaging artifact.

Links in this file are references to upstream materials, not replacements for license text or notices that must legally accompany a redistributed binary. The release-specific notice bundle must be reviewed against the actual files shipped in that release.
