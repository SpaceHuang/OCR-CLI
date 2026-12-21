#!/bin/bash
# Post-scan pipeline for the g1-crossmodel-live orchestrated run:
# prediction rebuild from the MERGED artifacts, official all re-eval
# (same wrapper/docker path as every prior official number), and the
# rescued_by provenance audit the review acceptance requires.
set -u
cd "$(dirname "$0")"
PY=./.venv/Scripts/python.exe
SCRIPTS=/d/Develop/OCR-CLI/scripts
NAME=g1-crossmodel-live

echo "=== export predictions $(date -Is) ==="
"$PY" "$SCRIPTS/export-omnidocbench-predictions.py" \
  --scans "scans/$NAME" --mapping pdfs/mapping.json \
  --out "predictions/$NAME" || { echo "EXPORT-FAIL"; exit 1; }

echo "=== official all eval $(date -Is) ==="
"$PY" "$SCRIPTS/run-omnidocbench-eval.py" --benchmark-root . \
  --gt dataset/OmniDocBench.json --predictions "predictions/$NAME" \
  --name "o3-$NAME-all" --workers 8 \
  || { echo "EVAL-FAIL"; exit 1; }

echo "=== rescued_by audit $(date -Is) ==="
"$PY" - "$NAME" << 'PYEOF'
import json, sys
from pathlib import Path
name = sys.argv[1]
root = Path("scans") / name
rescued, flagged, total = [], 0, 0
for cp in root.glob("*.checkpoint"):
    pass
for doc_dir in (p for p in root.iterdir() if p.is_dir() and not p.name.startswith("rescue-")):
    for cp_path in doc_dir.glob("page-*.checkpoint"):
        total += 1
        fields = {}
        for line in cp_path.read_text(encoding="utf-8").splitlines():
            key, _, value = line.partition("=")
            fields[key] = value
        if fields.get("degenerated") == "true" or fields.get("truncated") == "true":
            flagged += 1
        if fields.get("rescued", "none") != "none":
            rescued.append((doc_dir.name, fields.get("page"), fields.get("rescued")))
report = {
    "name": name,
    "checkpoint_pages": total,
    "flagged_pages_primary_decode": flagged,
    "rescued_pages": len(rescued),
    "rescued_detail": [
        {"doc": d, "page": p, "rescued_by": r} for d, p, r in rescued
    ],
}
out = Path("reports") / f"o3-{name}-all_rescued_by_audit.json"
out.write_text(json.dumps(report, indent=1, ensure_ascii=False), encoding="utf-8")
print(json.dumps({k: v for k, v in report.items() if k != "rescued_detail"}, indent=1))
print(f"audit written: {out}")
PYEOF
echo "POST-G1-CROSSMODEL-DONE $(date -Is)"
