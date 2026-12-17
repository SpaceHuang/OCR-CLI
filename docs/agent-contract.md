# The Agent Contract

> This is the formal reference for ocrx's machine interface, moved out of the README (npm-primary-distribution v0.3 §5.8).
> It is bound by the same compatibility gates as the CLI arguments — the behaviors below are interface, not implementation details.

The default report is a one-line human summary (`--report text`); the machine contract requires `--report json`.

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
| `78` | Launcher-specific: the npm launcher could not find or start the platform binary (stderr names the fix) |
| `130` | Cancelled (first Ctrl-C exits gracefully; resume with `--resume`) |

Multi-input runs aggregate to a single exit code: any `130` → `130`; any other hard failure → `3`; otherwise any `10` → `10`; otherwise `0`. Per-document outcomes are in `scan-summary.json`.

**Partial results are marked, never silent.** Pages that degenerated (repetition loop) or truncated are counted in `result.json` (`pages.degenerated` / `pages.truncated`) and flagged inline in `document.md` with a visible `⚠️ ocrx` blockquote — never present them as final content. Degenerated pages are never reused from checkpoints; rerunning with `--resume` retries them automatically. The bundled Skill adds triage guidance (for example, an unusually tall single page should be split and rescanned, not retried).

**Resume semantics.** `--resume` reuses only pages whose checkpoints match a compatibility identity: input hash, PDF identity, model/revision/profile/runtime/adapter, and prompt versions — anything that changed is re-processed. `--resume` and `--overwrite` are mutually exclusive.
