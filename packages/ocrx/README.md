# ocrx

**Agent-native, local-first PDF OCR.** Turn PDFs into Markdown with formulas, tables and figures, entirely on your machine.

**Agent 原生、本地优先的 PDF OCR。** 把 PDF 转成带公式、表格和插图的 Markdown，文档不出本机。

The npm package is named `@ocrx/ocrx`; it installs the `ocrx` command. / npm 包名是 `@ocrx/ocrx`，安装后得到的命令是 `ocrx`。

## Install / 安装

Requires Node.js and npm / 需要 Node.js 与 npm：

```bash
npm install -g @ocrx/ocrx
ocrx doctor
```

Supported platforms / 支持的平台：Windows x64（CPU 构建）、Apple 芯片 Mac（Metal 构建）。

## Use with an agent / 交给 Agent

For Claude Code, Codex and other agents / 用于 Claude Code、Codex 等 Agent：

```bash
ocrx skill install
```

Then tell your agent / 然后对 Agent 说："把这个 PDF 转成 Markdown"。

For DSH (DeepSeek Harness) / 用于 DSH：`dsh plugin --profile <name> add @ocrx/dsh`

## Use directly / 直接使用

```bash
ocrx scan /absolute/path/to/input.pdf --non-interactive
```

The first scan downloads about 1 GB of model weights / 首次扫描会下载约 1 GB 的模型权重。

OCR is probabilistic: review important results / OCR 结果需要人工复核。

## If `ocrx` says the binary package is missing

This npm package is a small launcher. The binary comes from a platform package (`@ocrx/ocrx-win32-x64` or `@ocrx/ocrx-darwin-arm64`) installed as an optional dependency. If it was skipped / 如果安装时被跳过：

```bash
npm install -g @ocrx/ocrx --include=optional
```

## License

Apache-2.0. Source / 源码：https://github.com/SpaceHuang/OCR-CLI
