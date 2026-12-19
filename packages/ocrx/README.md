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

## Start in three steps / 三步开始

```bash
npm install -g @ocrx/ocrx          # 1. install / 安装
ocrx skill install                 # 2. register the Skill / 注册 Skill
# 3. tell your agent / 3. 对 Agent 说：
#    "把这个 PDF 转成 Markdown"
```

After `ocrx skill install`, restart Claude Code or Codex and it handles the rest: model check, first-time download (about 1 GB, shown with progress), scanning, and delivery. / `ocrx skill install` 之后重启 Claude Code 或 Codex，剩下的由它完成：模型检查、首次下载（约 1 GB，有进度）、扫描和交付。

## What you need / 需要什么

- **Windows x64** — ships with the Vulkan build and its loader; only a graphics driver is required, no CUDA Toolkit. A discrete NVIDIA GPU turns pages in seconds instead of minutes; the default model uses about 3.3 GB of VRAM per `ocrx` process (running several processes each uses its own share). Without a usable GPU, `ocrx` automatically falls back to the CPU and produces identical output. / **Windows x64** — 自带 Vulkan 构建与运行库；只装显卡驱动即可，不需要 CUDA Toolkit。有独立显卡（如 NVIDIA）时每页以秒计，无显卡时自动用 CPU，输出相同。默认模型每个 `ocrx` 进程约占 3.3 GB 显存，多个进程各占一份。
- **macOS (Apple silicon)** — Metal build. / **Apple 芯片 Mac** — Metal 构建。
- Linux is not shipped yet. / Linux 暂不提供。

## Use directly / 直接使用

```bash
ocrx scan /absolute/path/to/input.pdf --offline
```

The first scan downloads about 1 GB of model weights (shown with progress). / 首次扫描会下载约 1 GB 的模型权重（有进度显示）。

OCR is probabilistic: review important results. Incomplete pages carry a visible `⚠️ ocrx` mark. / OCR 结果需要人工复核；未完成的页面带可见的 `⚠️ ocrx` 标记。

## If `ocrx` says the binary package is missing

This npm package is a small launcher. The binary comes from a platform package (`@ocrx/ocrx-win32-x64` or `@ocrx/ocrx-darwin-arm64`) installed as an optional dependency. If it was skipped / 如果安装时被跳过：

```bash
npm install -g @ocrx/ocrx --include=optional
```

Exit code `78` always means the launcher could not find or start the binary — its stderr names the fix. / 退出码 78 总是表示启动器找不到或无法启动二进制，stderr 会给出解法。

## Privacy / 隐私

Everything runs locally. PDFs, OCR text, and prompts never leave your machine. / 全程本地运行，PDF、识别文本与提示词不出本机。

## License

Apache-2.0. Source / 源码：https://github.com/SpaceHuang/OCR-CLI
