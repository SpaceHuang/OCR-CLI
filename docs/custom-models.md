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

Constraints: profiles come from the frozen vocabulary
{compact, balanced, quality, reference}; asset URLs must be plain HTTPS
(no userinfo, query, or fragment); `.gguf` suffix required (a suffix is
not a format proof — unsupported quantizations still fail at load).
Custom models never resolve as the implicit default or `auto` — select
them explicitly with `--model`.
