# Custom OCR model manifest templates (schema v1)

Ship-with-model templates for `ocrx model register` (requirement
`docs/requirement/custom-ocr-model-v0.1.md` §6.1/§7.0).

- `remote-manifest.example.json` — pinned HTTPS downloads (every asset
  declares `sha256` + `size_bytes` + `source_url`).
- `local-manifest.example.json` — offline import (`--assets`): pins are
  computed from the actual files (TOFU) at registration, so all three pin
  fields stay out.

## Three self-check signals (all three must hold before registering)

1. The weights are **GGUF** files and a matching **mmproj** projector
   (usually `mmproj-*.gguf`) exists — both files are required.
2. The model speaks the **Ovis protocol** (OvisOCR2/3 or a same-base
   finetune) — `adapter` must be `ovisocr2` or `ovisocr3`.
3. You can provide a **sha256 per file** (remote manifest), or the files
   are already local (`--assets` import).

Statically registrable ≠ runtime-compatible: the suffix check is not a
format proof; a fake `.gguf` or an unsupported quantization fails at load
time. `ocrx model check` prints the honest boundary.

## Where to get sha256 values

- HuggingFace file rows show the sha256 (copy it).
- `huggingface-cli download ...` prints per-file metadata.
- Local files:
  - Windows PowerShell: `Get-FileHash -Algorithm SHA256 <file>`
  - macOS/Linux: `shasum -a 256 <file>`

## Paths

```bash
# A: remote manifest (download happens at install, after the consent gate)
ocrx model check my-model.json
ocrx model register my-model.json
ocrx model install --model my-model balanced

# B: local import (single transaction: TOFU pins + copy install, zero network)
ocrx model check my-model.json --assets ./gguf
ocrx model register my-model.json --assets ./gguf
ocrx scan sample.pdf --model my-model -o ./out
```

Batch registration is safe to re-run (register is idempotent for an
unchanged manifest):

```bash
for m in models/*.json; do ocrx model register "$m"; done
```
