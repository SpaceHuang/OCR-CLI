<div align="center">
  <img src="assets/poster/ocrx-poster-1280x640.png" alt="ocrx — agent-native, local-first OCR" width="830" />
</div>

# OCR-CLI (`ocrx`)

[![CI](https://github.com/SpaceHuang/OCR-CLI/actions/workflows/ci.yml/badge.svg)](https://github.com/SpaceHuang/OCR-CLI/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/SpaceHuang/OCR-CLI)](https://github.com/SpaceHuang/OCR-CLI/releases)

English | [简体中文](README.zh-CN.md)

**The agent-native, local-first OCR CLI.** One sentence to your agent turns whole folders of PDFs into Markdown with formulas, tables, and figures — single binary, zero environment, nothing leaves your machine, 90+ Overall on the full OmniDocBench set, 9.6× GPU speedup.

**Hand it to your agent in one sentence · Unattended batch runs · Documents stay local · Saves tokens · 90+ measured · 9.6× speedup · Single binary · Apache-2.0**

> **Status: development preview**
>
> v0.1 is being validated on macOS arm64 and Windows x64 (CPU, with an opt-in Vulkan GPU build). Runtime packaging, long-document resource behavior, and final release licensing artifacts are still being frozen. See [Status and limitations](#status-and-limitations).

## Why agent-native

**Agent-native, not agent-friendly**: the machine contract is the primary interface and humans supervise. This is not a slogan — it shows up in four design decisions:

1. **Contract first.** Opt in with `--report json` and `stdout` carries exactly the final JSON (single input = `result.json`, multi-input = `scan-summary.json`); progress and document boundaries go to `stderr`, and JSON-mode errors land on stdout (single-input) or stderr (multi-input); exit codes carry full semantics (`10` = partial success, `130` = resumable cancel); errors are structured objects (`code`, `kind`, `message`, `cause`, `suggestion`).
2. **Self-recovery.** Per-page checkpoints resume interrupted scans; partially completed documents keep auditable artifacts; switching models or parameters never reuses stale checkpoints.
3. **Zero-config setup, auditable supply chain.** The first scan auto-installs the recommended profile — pinned revision, SHA-256-verified, Apache-2.0; `--offline` forbids all downloads; explicit consent gates apply to custom-model installs and the DSH plugin's model setup.
4. **Human verification has hooks.** Incomplete pages carry a visible `⚠️ ocrx` marker inside `document.md`, and `result.json` counts degenerated and truncated pages — the agent does the work; humans hold the critical gate.

Beyond agent-native, it is also:

- **Documents never leave the machine.** Where do your documents go? Nowhere. Rendering, recognition, and writing all happen on one machine — and as a bonus it saves tokens: your agent reads Markdown text instead of page images, an order of magnitude cheaper.
- **One binary, zero environment.** A single executable you can copy and run — no Python, no conda, no CUDA toolkit; the optional table-reread engine is a separate sidecar that skips itself automatically when unconfigured.
- **Swap models freely.** Two built-in models with memory-based auto-selection and auto-install; your own GGUF joins the pipeline with a single manifest (see [Custom models](#custom-models-user-manifests-v01)).
- **Open source, auditable.** Apache-2.0; model weights pinned by revision with SHA-256; benchmark manifests frozen and reproducible.

## Quick start

### Path 1: hand it to your agent (recommended)

**DSH (DeepSeek Harness) users** — the only required manual step is installing the plugin:

```bash
dsh plugin --profile <name> add @ocrx/dsh
```

Then just tell your agent "convert xx.pdf to Markdown". The tool schemas enter the system prompt automatically; when model weights are missing, the agent tops them up after asking for your consent in the conversation — zero documentation, first result within two turns.

**Other agent environments (Claude Code / Codex, etc.)** — install the bundled Agent Skill:

```bash
ocrx skill install
```

The Skill encodes the safe-usage playbook: run `ocrx doctor --report json` first, absolute paths, data stays local, human verification of final artifacts; it never downloads model files.

### Path 2: humans, directly

```bash
# Self-check: runtime, backend, and model environment.
ocrx doctor

# Scan one PDF (the recommended profile installs automatically on first use).
ocrx scan /absolute/path/to/input.pdf --non-interactive

# Batch: several PDFs, or every *.pdf in a directory, in one invocation.
ocrx scan doc-a.pdf doc-b.pdf ./more-pdfs/ --output-dir /absolute/output/root --non-interactive

# Resume an interrupted scan.
ocrx scan /absolute/path/to/input.pdf --resume --non-interactive
```

In scripts and automation, use absolute paths for inputs and `--output-dir`, and keep `--non-interactive`. From a source checkout, prefix commands with `cargo run -p ocrx --`.

## Quality and speed

Scores and timing come from the full OmniDocBench v1.6 set (1,651 pages), official toolkit scoring.

| Model × backend | Overall | Text | Formula CDM | Table TEDS |
| --- | ---: | ---: | ---: | ---: |
| OvisOCR3 quality (default model, measured on CUDA) | **90.10** | 93.2 | 96.8 | 80.3 |
| OvisOCR3 quality (measured on Vulkan, quality ceiling) | 90.87 | 93.4 | 97.7 | 81.5 |
| OvisOCR2 balanced (fallback model, auto-selected on 6–7 GiB machines) | 88.45 | 92.8 | 94.3 | 78.3 |

Speed: on an RTX 4090 D 24 GB (default model, `quality` profile), the full set scans in about **98 minutes** on the CUDA backend and ~110 minutes on Vulkan — roughly 3.5–4.0 s per page end-to-end, including rendering and merging. That is the heaviest case: every page in the set is a pure image. Pages with an embedded text layer (born-digital PDFs) skip the recognition model entirely and read the native text — much faster, and the text is exact extraction rather than probabilistic recognition. Apple silicon uses Metal; CPU remains the always-available baseline.

Reproducibility and details: [benchmarks/omnidocbench](benchmarks/omnidocbench/).

## The Agent Contract

**The Agent Contract is the name of ocrx's machine interface** — bound by the same compatibility gates as the CLI arguments. The behaviors below are interface, not implementation details. The default report is a one-line human summary (`--report text`); the machine contract requires `--report json`.

**Read stdout, watch stderr.** A single-input scan with `--report json` prints exactly one JSON object — `result.json` — to stdout. A multi-input scan prints exactly one JSON object — the aggregate `scan-summary.json` — to stdout, with per-document JSON on disk. Errors in JSON mode are structured objects (`code`, `kind`, `message`, `cause`, `suggestion`) on stdout (single-input) or stderr (multi-input). Everything else, including `--progress jsonl` lines, is on stderr.

**Progress lines** (`--progress jsonl`), one JSON object per line on stderr (the CLI buffers progress output and writes it as the run completes — treat it as a parseable run record, not a live feed):

```text
{"schema_version":1,"event":"analyzing","page":null,"completed":12,"total":30}
{"schema_version":1,"event":"recognizing","page":3,"completed":418,"total":1024}
```

**Exit codes:**

| Code | Meaning |
| --- | --- |
| `0` | Success |
| `2` | Usage error (bad arguments, multi-input without `--output-dir`, out-of-range page selection) |
| `3` | Input/PDF failure (missing or unreadable PDF) |
| `4` | Model failure (model preparation or install errors) |
| `5` | Offline/disk/output-write failure |
| `6` | Runtime failure (requested device unavailable, profile recommendation failed) |
| `9` | Output-policy rejection (existing output without `--overwrite`/`--resume`) |
| `10` | Partial success — some pages failed, truncated, or degenerated; see `result.json` |
| `130` | Cancelled (first Ctrl-C exits gracefully; resume with `--resume`) |

Multi-input runs aggregate to a single exit code: any `130` → `130`; any other hard failure → `3`; otherwise any `10` → `10`; otherwise `0`. Per-document outcomes are in `scan-summary.json`.

**Partial results are marked, never silent.** Pages that degenerated (repetition loop) or truncated are counted in `result.json` (`pages.degenerated` / `pages.truncated`) and flagged inline in `document.md` with a visible `⚠️ ocrx` blockquote — never present them as final content. Degenerated pages are never reused from checkpoints; rerunning with `--resume` retries them automatically. The bundled Skill adds triage guidance (for example, an unusually tall single page should be split and rescanned, not retried).

**Resume semantics.** `--resume` reuses only pages whose checkpoints match a compatibility identity: input hash, PDF identity, model/revision/profile/runtime/adapter, and prompt versions — anything that changed is re-processed. `--resume` and `--overwrite` are mutually exclusive.

## DSH plugin (DeepSeek Harness)

The npm package [`@ocrx/dsh`](https://www.npmjs.com/package/@ocrx/dsh) — one command brings ocrx into DSH:

```bash
dsh plugin --profile <name> add @ocrx/dsh
```

- Platform binaries ship inside the package (Windows x64 / macOS arm64) — it works right after install, no config file changes;
- Contributes the `ocrx_scan` / `ocrx_doctor` / `ocrx_model` / `ocrx_model_install` tools and the `/ocrx` slash command;
- When model weights are missing, the agent downloads and installs them only after asking for your consent in the conversation — the consent mechanism is implemented by the plugin itself, not by the platform;
- `ocrx_scan` always runs under a download-forbidden policy: silent downloads are architecturally impossible.

## What a scan produces

Each scanned document lands in its own output directory:

```text
<output-dir>/
├── document.md                   # merged Markdown; incomplete pages carry a visible "⚠️ ocrx" blockquote
├── page-NNNN.md                  # per-page Markdown
├── page-NNNN.checkpoint          # per-page resume checkpoints
├── page-NNNN.routing.json        # per-page routing sidecar (native text vs OCR)
├── result.json                   # machine-readable result, schema_version 3
└── images/
    ├── page-NNNN-figure-NNN.png  # cropped figures (always kept)
    └── page-NNNN.png             # full-page renders (kept only with --keep-pages)
```

`result.json` records the outcome an agent needs: `status` (`success` or `partial`), the resolved model identity (name, profile, revision, quantization), backend, `pages` counts (total/completed/failed/truncated/degenerated), `routing_counts` (native text vs OCR pages), image counts, `elapsed_ms`, `warnings`, and per-page `diagnostics`.

A batch run additionally writes one aggregate `scan-summary.json` to the output root with per-document `input`, `output_dir`, `status`, and `exit_code`.

## Installation

### Release archives

Download the archive for your platform from [Releases](https://github.com/SpaceHuang/OCR-CLI/releases) and run the bundled installer:

- **macOS arm64**: the archive contains the `ocrx` binary, the Agent Skill, the PDFium library, and checksums.
- **Windows x64**: `install.ps1` installs the CPU binary (current archives ship CPU only; GPU variants are packaged separately — see [GPU acceleration](#gpu-acceleration-windows-vulkan)).

Release archives do not include model weights — see [Model management](#model-management).

### From source

```bash
cargo build --release -p ocrx
bash scripts/install.sh        # macOS; Windows uses scripts/install.ps1
```

Development checks: `cargo build --workspace && cargo test --workspace`, plus focused helpers under [`scripts/`](scripts/).

## Model management

Model files are large, revisioned artifacts, so they are managed separately from the binary and verified against pinned SHA-256 values ([`assets/manifests/`](assets/manifests/)). You rarely need to do this by hand: **the first scan installs the recommended profile automatically** from pinned Apache-2.0 sources.

```bash
ocrx model list                        # installed profiles
ocrx model recommend --report json     # what this machine should run (InstallPlan JSON)
ocrx model install balanced            # install a specific profile
ocrx model verify balanced             # re-verify downloaded hashes
ocrx model remove balanced
```

Weights cache to `<cache-root>/ocrx/models/<model>/<revision>/…`, overridable with the `OCRX_MODEL_CACHE` environment variable. `--offline` never downloads: with assets already installed it runs fully local; with assets missing it fails instead of reaching the network.

## Custom models (user manifests, v0.1)

Models with the SAME architecture and different weights (community
quantizations, Ovis-base finetunes, offline conversions) register as pure
data — no rebuild, and the manifest language cannot express anything that
needs new code:

```bash
# 1. Copy a template and fill in your files.
#    assets/manifests/custom-model-template/{remote,local}-manifest.example.json

# 2. Zero-side-effect static pre-check (per-item verdict table).
cargo run -p ocrx -- model check my-model.json            # remote pins
cargo run -p ocrx -- model check my-model.json --assets ./gguf   # local files

# 3a. Remote registration (download happens at install, after the consent gate).
cargo run -p ocrx -- model register my-model.json
# 3b. Local import (single transaction: hashes pinned from the files (TOFU),
#     assets copied, zero network).
cargo run -p ocrx -- model register my-model.json --assets ./gguf

# 4. Install + use (custom installs ALWAYS require consent: interactively,
#    or --non-interactive --license-accepted for this one invocation).
cargo run -p ocrx -- model install --model my-model balanced
cargo run -p ocrx -- scan paper.pdf --model my-model -o ./out
```

Hash one-liners: Windows `Get-FileHash -Algorithm SHA256 <file>` /
macOS-Linux `shasum -a 256 <file>` / HuggingFace file rows show the sha256.
`ocrx model list` appends registered custom models; `ocrx model
unregister <id> [--force]` removes the registration (and with `--force`
every revision directory). Batch registration is idempotent:
`for m in models/*.json; do ocrx model register "$m"; done`.

Constraints: profiles come from the frozen vocabulary
{compact, balanced, quality, reference}; asset URLs must be plain HTTPS
(no userinfo, query, or fragment); `.gguf` suffix required (a suffix is
not a format proof — unsupported quantizations still fail at load).
Custom models never resolve as the implicit default or `auto` — select
them explicitly with `--model`.

## Scan options

```text
--output-dir <DIR>          Write artifacts to an explicit directory (required for multi-input)
--pages <SELECTION>         Process selected pages, e.g. 1,3-5
--model <MODEL>             ovisocr3 (default) | ovisocr2
--model-profile <PROFILE>   auto|compact|balanced|quality|reference
--device <DEVICE>           auto|cpu|metal|cuda|vulkan
--pdf-mode <MODE>           auto|text|ocr — route text-layer pages to native extraction
--report <FORMAT>           text|json
--progress <MODE>           auto|bar|plain|jsonl|off
--dpi <N>                   Page render resolution (1-600, default 300)
--password <VALUE>          Password for encrypted PDFs
--offline                   Never download model assets
--non-interactive           Disable interactive prompts
--resume                    Resume an interrupted scan (mutually exclusive with --overwrite)
--overwrite                 Allow replacing existing output
--keep-pages                Keep rendered full-page images
```

Run `ocrx help scan` for the full list, including layout-model and table re-read options.

## Batch scanning

Multiple inputs (or a directory of PDFs) scan as one orchestrated invocation: model verification and loading happen once, and every document keeps its own output contract (per-document output directory, `document.md`, `result.json`, resume and cancel semantics).

```bash
ocrx scan doc-a.pdf doc-b.pdf ./more-pdfs/ --output-dir /absolute/output/root --non-interactive
```

With multiple resolved inputs, `--output-dir` is required and becomes the output root: each document lands in `<root>/<stem>-<hash8>/`, where `hash8` is the first 8 hex digits of the SHA-256 of the normalized input path — deterministic, so downstream tooling can predict paths. A document that cannot be read is reported and skipped while the rest continue. A single-input scan keeps the historical behavior (`<input-dir>/<stem>-ocr` output unless `--output-dir` is given).

## Models, memory rule, and profiles

Two models are supported with `--model`: [OvisOCR3](https://huggingface.co/ATH-MaaS/OvisOCR3) (default, `quality` profile with Q8_0 — the actually available community conversion set; see the release notes for the freeze table) and [OvisOCR2](https://huggingface.co/ATH-MaaS/OvisOCR2) (fallback, with `compact`, `balanced`, `quality`, and `reference` profiles).

With no explicit `--model`, the memory rule picks for you: `>= 8 GiB` RAM runs OvisOCR3 quality, `6-7 GiB` automatically falls back to OvisOCR2 balanced, `< 6 GiB` reports a floor error. An explicit `--model` is always honored as-is. The project does not claim support for HunyuanOCR or other model families in v0.1.

### Profile selection

Profile quality differences are small — picking one is a speed-and-VRAM decision, not a quality decision: prefer `balanced` (the recommended default) when it fits in memory, `compact` for tight budgets. The default `auto` picks by the memory rule; pass `--model-profile balanced` explicitly to lock a tier.

## GPU acceleration (Windows Vulkan)

Windows builds default to the CPU baseline — current release archives ship the CPU build only, and GPU variants are build/packaging opt-ins:

```bash
# Build the Vulkan variant (requires VULKAN_SDK with Bin/glslc.exe on PATH).
cargo build --release -p ocrx --features vulkan
ocrx scan input.pdf --device vulkan --non-interactive

# Package the CPU binary plus GPU variants in one archive. Vulkan runs on
# driver-only machines; a CUDA build additionally imports the CUDA Toolkit
# runtime (cudart64_12.dll / cublas64_12.dll — the Toolkit, not the driver),
# so those DLLs must be bundled for driver-only machines.
powershell -File scripts/package-windows-x64.ps1 -GpuPackages vulkan,cuda
```

When an archive carries a GPU variant, `install.ps1` launch-verifies it and promotes it to the default `ocrx.exe` (the CPU build is kept as `ocrx-cpu.exe`); a failed launch falls back to CPU. `--device auto` picks the first available backend in the order metal > cuda > vulkan > cpu. Measured on the 30-page OvisOCR2 gate set (RTX 4090 D): Vulkan reaches ~9.6× CPU throughput with page-for-page-consistent output (mean text similarity 0.9999, minimum 0.9974). A CUDA build measured 11–15% faster than Vulkan end-to-end on the current runtime and default model (90.10 vs 90.87 on the full set), but its CUDA-runtime dependency means driver-only machines fall back to CPU until the runtime DLLs are bundled into the archives.

## Status and limitations

This repository is not yet a production release; pre-release validation is still in progress, so treat it as pre-production software. The current scope is intentionally narrow: two built-in models, macOS arm64 and Windows x64 packaging; behavior is defined by this README and `ocrx help`.

OCR output is probabilistic and may contain incorrect or incomplete text, formulas, tables, reading order, or visual-region coordinates. Results for important documents must be manually reviewed. Do not rely on OCR-CLI as the sole source of truth for legal, financial, medical, compliance, or archival decisions.

PDF complexity can affect memory use and runtime. Encrypted PDFs, malformed PDFs, unusual page sizes, and very long documents may require additional validation. The project does not currently promise a stable resource ceiling for every real-world PDF. The official OvisOCR2 model card also notes that parsing errors can occur despite filtering and quality-assurance procedures — see the [OvisOCR2 model card](https://huggingface.co/ATH-MaaS/OvisOCR2) for model-specific limitations.

## Model provenance and licensing

OCR-CLI does not bundle model weights in its release archive. The current manifest identifies the following model assets:

| Asset | Source and revision | License/status |
| --- | --- | --- |
| OvisOCR2 base model | [ATH-MaaS/OvisOCR2](https://huggingface.co/ATH-MaaS/OvisOCR2) | Apache-2.0 as declared by the model card |
| GGUF quantization | [Abiray/OvisOCR2-GGUF](https://huggingface.co/Abiray/OvisOCR2-GGUF), revision `8a22290a0c42dbcf84739d6d4c2763f877494ae0` | Apache-2.0 as declared by the model repository; verify the upstream terms before redistribution |
| Multimodal projector | `mmproj-F16.gguf` from the selected GGUF repository | Must be kept with its source and license metadata |
| Base-model lineage | [Qwen/Qwen3.5-0.8B](https://huggingface.co/Qwen/Qwen3.5-0.8B) | Refer to the upstream model card and license |

The machine-readable manifest, including profile sizes, source URLs, and SHA-256 values, is stored at [`assets/manifests/ovisocr2/`](assets/manifests/ovisocr2/). A model license is separate from the OCR-CLI source-code license. Users and distributors are responsible for complying with the terms that apply to each model file they download or redistribute.

## PDFium and runtime dependencies

OCR-CLI uses the following important upstream components:

- [PDFium](https://github.com/chromium/pdfium), accessed through the [`pdfium-render`](https://github.com/ajrcarey/pdfium-render) Rust wrapper, for PDF rendering. The recorded macOS/Windows packaging baseline uses community-built binaries from [`bblanchon/pdfium-binaries`](https://github.com/bblanchon/pdfium-binaries) based on Chromium PDFium; check the release manifest for the exact binary revision and notices;
- [llama.cpp](https://github.com/ggml-org/llama.cpp) and its [multimodal/libmtmd support](https://github.com/ggml-org/llama.cpp/blob/master/tools/mtmd/README.md), accessed through Rust bindings, for local multimodal inference;
- Rust ecosystem dependencies listed in [`Cargo.toml`](Cargo.toml) and [`Cargo.lock`](Cargo.lock).

When a release archive contains `lib/libpdfium.dylib`, the archive must include the applicable PDFium and Chromium third-party notices. PDFium redistribution requires preservation of the relevant copyright notices, license conditions, and disclaimers. The final release must also ship a complete third-party license inventory; see the repository release checklist before redistribution.

## Acknowledgements

OCR-CLI would not be possible without the following projects and contributors:

- [ATH-MaaS/OvisOCR2](https://huggingface.co/ATH-MaaS/OvisOCR2) and the authors of the [OvisOCR2 technical report](https://arxiv.org/abs/2607.13639);
- [Abiray/OvisOCR2-GGUF](https://huggingface.co/Abiray/OvisOCR2-GGUF) for the selected GGUF quantization and multimodal projector distribution;
- [Qwen/Qwen3.5-0.8B](https://huggingface.co/Qwen/Qwen3.5-0.8B) for the base-model lineage identified for OvisOCR2;
- [llama.cpp](https://github.com/ggml-org/llama.cpp) and its contributors for local inference and libmtmd;
- [PDFium](https://github.com/chromium/pdfium) and Chromium contributors, the [`pdfium-render`](https://github.com/ajrcarey/pdfium-render) Rust wrapper, and [`bblanchon/pdfium-binaries`](https://github.com/bblanchon/pdfium-binaries) for the community-built PDFium binaries used by the recorded packaging baseline;
- the Rust compiler, Cargo, and the open-source crates listed in the project dependency metadata.

See [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) for principal dependency links and release attribution requirements. It is a summary; binary releases still need a complete, version-specific inventory of bundled software and applicable notices.

If you use OvisOCR2 in academic work, please cite the technical report using the citation provided by the [official model card](https://huggingface.co/ATH-MaaS/OvisOCR2#citation).

## License

The OCR-CLI source code is intended to be distributed under the Apache License, Version 2.0, as declared in the Rust workspace metadata. Principal third-party components and the release review checklist are documented in [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md). The repository must still include the complete Apache-2.0 license text and a release-specific review of third-party notices before a public release is published.

Model weights, PDFium binaries, llama.cpp-derived components, and other dependencies may be subject to separate licenses and notices. See the upstream sources and the final release's third-party attribution files for the terms that apply to each component.

## Further documentation

- [Agent Skill definition](assets/skills/ocrx/SKILL.md)
- [DSH plugin (npm @ocrx/dsh)](https://www.npmjs.com/package/@ocrx/dsh)

Implementation plans and internal development notes are maintained in the repository for contributors but are not part of the end-user documentation.
