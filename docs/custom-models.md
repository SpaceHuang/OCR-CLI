# Custom models (user manifests, v0.1)

> Moved out of the README (npm-primary-distribution v0.3 §5.8).

Models with the SAME architecture and different weights (community
quantizations, Ovis-base finetunes, offline conversions) register as pure
data — no rebuild, and the manifest language cannot express anything that
needs new code:

```bash
# 1. Copy a template and fill in your files.
#    assets/manifests/custom-model-template/{remote,local}-manifest.example.json

# 2. Zero-side-effect static pre-check (per-item verdict table).
ocrx model check my-model.json                  # remote pins
ocrx model check my-model.json --assets ./gguf  # local files

# 3a. Remote registration (download happens at install, after the consent gate).
ocrx model register my-model.json
# 3b. Local import (single transaction: hashes pinned from the files (TOFU),
#     assets copied, zero network).
ocrx model register my-model.json --assets ./gguf

# 4. Install + use (custom installs ALWAYS require consent: interactively,
#    or --non-interactive --license-accepted for this one invocation).
ocrx model install --model my-model balanced
ocrx scan paper.pdf --model my-model -o ./out
```

Hash one-liners: Windows `Get-FileHash -Algorithm SHA256 <file>` /
macOS-Linux `shasum -a 256 <file>` / HuggingFace file rows show the sha256.
`ocrx model list` appends registered custom models; `ocrx model
unregister <id> [--force]` removes the registration (and with `--force`
every revision directory). Batch registration is idempotent:
`for m in models/*.json; do ocrx model register "$m"; done`.

## Constraints (four hard rules your manifest must pass)

1. **The profile must be exactly one of four fixed words**: `compact`, `balanced`, `quality`, or `reference` — the only profile names the CLI knows; anything else is rejected at the pre-check.
2. **The download URL must be a plain HTTPS direct link**, like `https://host/path/model.gguf`. No embedded credentials (`https://user:pass@host/…`), no query strings (such as `?download=true`), no `#fragments`. Why: the manifest pins the URL verbatim and it participates in verification — credentials could leak into the manifest file, and variable URLs would break "the same URL always yields the same file" reproducibility.
3. **The filename must end in `.gguf`.** That is only the first gate: it proves the extension, not the content. A malformed file, or a quantization the runtime does not know, passes registration and still fails later when the model actually loads.
4. **Custom models are never auto-selected.** Memory-based auto-selection and `auto` only ever choose the two built-in models; to use a custom model you must pass `--model <name>` explicitly every time. Why: registering or removing a custom model must never silently change what a plain scan does — default behavior has to stay predictable.
