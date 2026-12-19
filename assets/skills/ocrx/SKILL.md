---
name: ocrx
description: Run local PDF OCR with the ocrx CLI and deliver Markdown.
version: 0.2.1
source: ocrx
---

# ocrx — PDF to Markdown

Binary: `{{OCRX_BINARY}}`

1. Run `ocrx doctor --report json` first. Decide from `installed_profiles` whether the model is already installed — `ocrx model list` prints the OPTIONAL catalog and looks the same on a machine with nothing installed, so it must not be used for this check.
2. If the model is not installed: run `ocrx model recommend --report json`, tell the user the download size, then run `ocrx model install` (bare = the recommended tier). Expect more than 2 minutes on first install — run it in the background, not inside a tool timeout.
3. Scan with `--offline` and ABSOLUTE paths: `ocrx scan <absolute-input.pdf> --offline --output-dir <absolute-dir>`. Do not pass `--model`; use the default model.
4. Exit code `10` (partial): read `result.json` `pages.degenerated`/`truncated` counts. Degenerated pages retry automatically on `--resume`; the merged `document.md` marks incomplete pages with a visible `⚠️ ocrx` line — never present those pages as final content.
5. Exit code `130` (cancelled): re-run with `--resume` to continue from the checkpoint.
6. Exit code `78`: the launcher could not find the platform binary — relay its stderr hint (reinstall with `npm install -g @ocrx/ocrx --include=optional`) and stop.
7. Any other non-zero exit: report the code and stderr to the user and stop.
8. Deliver `document.md`, ask the user to review it, and keep everything local — never upload PDFs, OCR text, prompts, tokens, or credentials.
