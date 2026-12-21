#!/usr/bin/env python3
"""M4/M5 crop-reread feasibility probe (next-phase proposal spike, 2026-11-14).

Validates the core hypothesis of proposal levers M4 (table crop re-read) and
M5 (formula crop re-read) BEFORE any product code is written:

  "Reading a table/formula region as its own crop PDF — so the region owns the
  whole token grid instead of a fraction of a full page — beats full-page
  decode on TEDS/CDM."

Method: GT-annotated region boxes (poly) are used as a perfect-layout oracle.
Each selected table/equation is cropped from the ORIGINAL dataset image
(native pixels, no PDFium budget pressure), wrapped into a one-page PDF via
img2pdf with the same 300-DPI layout as build-omnidocbench-pdfs.py, scanned
with the acceptance binary, and scored with the official pdf_validation.py
(quick_match) against a crop-local GT subset. Results are paired per sample
against the landing full-page decode (same binary, same generation).

Arms (scan dirs + eval names):
  - baseline full-page 1024 ....... reused from q13-landing-all per-table /
                                    per-sample JSONs (same binary, no rescan)
  - crop @ 1024 ................... scans/m4m5-crop-1024  / m4m5-crop-1024
  - crop @ 2048 ................... scans/m4m5-crop-2048  / m4m5-crop-2048
  - full page @ 2048 (attribution) scans/m4m5-full-2048  / m4m5-full-2048

Pre-registered verdict lines (report stage):
  M4 GO  : good-page tables mean paired dTEDS(crop1024-full1024) >= +0.08,
           good-band (TEDS >= 0.85) mean delta >= -0.02 (no systemic
           regression), bad-page rescue rate >= 50% (landing missing or
           < 0.3 -> crop >= 0.5).
  M5 GO  : worst-band formulas mean paired dCDM >= +0.05, no band regression
           beyond -0.02 mean.
  The probe validates the REGION-RESOLUTION hypothesis only; model-emitted
  bbox quality (the real M4 trigger input) is a separate, already-flagged
  risk and is NOT tested here.

Usage:
  omnidocbench-crop-probe.py select  --benchmark-root benchmarks/omnidocbench
  omnidocbench-crop-probe.py report  --benchmark-root benchmarks/omnidocbench \
      [--arms m4m5-crop-1024,m4m5-crop-2048,m4m5-full-2048]
"""
from __future__ import annotations

import argparse
import copy
import io
import json
import random
import statistics
import sys
from collections import Counter
from pathlib import Path

import img2pdf
from PIL import Image

RENDER_DPI = 300
SEED = 20261114
CROP_MARGIN_RATIO = 0.02
# per-page cap so multi-table research_report pages cannot dominate a band
PER_PAGE_CAP = 2

LANG_EN = "english"
LANG_ZH = "simplified_chinese"


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("stage", choices=["select", "report"])
    parser.add_argument("--benchmark-root", type=Path, required=True)
    parser.add_argument("--arms", default="m4m5-crop-1024,m4m5-crop-2048,m4m5-full-2048",
                        help="comma-separated eval run names for the report stage")
    parser.add_argument("--tables-worst", type=int, default=20)
    parser.add_argument("--tables-mid", type=int, default=20)
    parser.add_argument("--tables-good-en", type=int, default=20)
    parser.add_argument("--tables-good-zh", type=int, default=20)
    parser.add_argument("--tables-bad", type=int, default=20)
    parser.add_argument("--formulas-worst", type=int, default=30)
    parser.add_argument("--formulas-random", type=int, default=30)
    return parser.parse_args(argv)


def load_json(path: Path):
    with open(path, encoding="utf-8") as fh:
        return json.load(fh)


def parse_key(key: str) -> tuple[str, int]:
    """'<image-path>_[idx]' -> (image-path, idx); caller strips the extension."""
    left, _, right = key.rpartition("_[")
    return left, int(right.rstrip("]"))


def table_of_page(gt_item: dict) -> list[int]:
    return [i for i, d in enumerate(gt_item.get("layout_dets", []))
            if d.get("category_type") == "table"]


def equation_of_page(gt_item: dict) -> list[int]:
    return [i for i, d in enumerate(gt_item.get("layout_dets", []))
            if d.get("category_type") in ("equation_isolated", "equation_semantic")]


def category_index_map(gt_item: dict, dets_idx: list[int]) -> dict[int, int]:
    """layout_dets index -> per-category ordinal (matches toolkit sample keys)."""
    return {det_i: ord_i for ord_i, det_i in enumerate(dets_idx)}


def crop_box(poly: list, page_w: int, page_h: int) -> tuple[int, int, int, int] | None:
    xs = [float(v) for v in poly[0::2]]
    ys = [float(v) for v in poly[1::2]]
    x0, x1 = max(xs), min(xs)  # poly winding unknown; min/max is robust
    y0, y1 = min(ys), max(ys)
    margin = CROP_MARGIN_RATIO * max(x1 - x0, y1 - y0)
    x0 = max(0, int(min(xs) - margin)); x1 = min(page_w, int(max(xs) + margin) + 1)
    y0 = max(0, int(y0 - margin)); y1 = min(page_h, int(y1 + margin) + 1)
    if x1 - x0 < 32 or y1 - y0 < 32:
        return None
    return x0, y0, x1, y1


def wrap_pdf(png_path: Path, pdf_path: Path) -> int:
    payload = png_path.read_bytes()
    layout = img2pdf.get_fixed_dpi_layout_fun((RENDER_DPI, RENDER_DPI))
    pdf_path.write_bytes(img2pdf.convert(payload, layout_fun=layout))
    return pdf_path.stat().st_size


def build_crop_gt(orig_item: dict, crop_stem: str, det: dict, cw: int, ch: int) -> dict:
    entry = copy.deepcopy(orig_item)
    entry["page_info"]["image_path"] = f"{crop_stem}.png"
    entry["page_info"]["width"] = cw
    entry["page_info"]["height"] = ch
    new_det = copy.deepcopy(det)
    new_det["poly"] = [0, 0, cw, 0, cw, ch, 0, ch]
    entry["layout_dets"] = [new_det]
    return entry


# ---------------------------------------------------------------- select ----

def select(args) -> int:
    root: Path = args.benchmark_root
    rng = random.Random(SEED)

    gt = load_json(root / "dataset" / "OmniDocBench.json")
    landing_teds = load_json(root / "reports" /
                             "omnidocbench-q13-landing-all_quick_match_table_per_table_TEDS.json")
    landing_cdm = load_json(root / "reports" /
                            "omnidocbench-q13-landing-all_quick_match_display_formula_per_sample_CDM.json")
    export_report = load_json(root / "reports" / "q13-landing-full-balanced-export-report.json")

    bad_stems = {p["stem"] for p in export_report["pages"]
                 if p.get("degenerated") or p.get("truncated")}

    teds_by_stem: dict[str, dict[int, float]] = {}
    for k, v in landing_teds.items():
        img_path, idx = parse_key(k)
        stem = img_path.rsplit(".", 1)[0]
        teds_by_stem.setdefault(stem, {})[idx] = v["TEDS"]
    cdm_by_stem: dict[str, dict[int, float]] = {}
    for k, v in landing_cdm.items():
        img_path, idx = parse_key(k)
        stem = img_path.rsplit(".", 1)[0]
        cdm_by_stem.setdefault(stem, {})[idx] = v

    out = root / "crop-probe"
    img_dir = out / "images"; pdf_dir = out / "pdfs"
    full_pdf_dir = out / "pdfs-full-2048"
    for d in (img_dir, pdf_dir, full_pdf_dir):
        d.mkdir(parents=True, exist_ok=True)

    samples: list[dict] = []

    def take_table(gt_idx: int, det_i: int, cat_i: int, band: str,
                   kind: str = "table") -> bool:
        item = gt[gt_idx]
        stem = item["page_info"]["image_path"].rsplit(".", 1)[0]
        if any(s["orig_stem"] == stem and s["cat_idx"] == cat_i and s["kind"] == kind
               for s in samples):
            return False
        page_count = sum(1 for s in samples if s["orig_stem"] == stem and s["kind"] == kind)
        if page_count >= PER_PAGE_CAP and not (band.startswith("bad") or band == "eq-bad"):
            return False
        samples.append({
            "kind": kind, "orig_stem": stem, "det_idx": det_i, "cat_idx": cat_i,
            "orig_image": item["page_info"]["image_path"],
            "band": band, "lang": item["page_info"]["page_attribute"].get("language"),
            "source": item["page_info"]["page_attribute"].get("data_source"),
            "landing_teds": teds_by_stem.get(stem, {}).get(cat_i),
        })
        return True

    # -- tables on good pages -------------------------------------------------
    good_tables = []
    for gi, item in enumerate(gt):
        stem = item["page_info"]["image_path"].rsplit(".", 1)[0]
        if stem in bad_stems:
            continue
        cmap = category_index_map(item, table_of_page(item))
        for det_i, cat_i in cmap.items():
            v = teds_by_stem.get(stem, {}).get(cat_i)
            if v is not None:
                good_tables.append((gi, det_i, cat_i, v))
    worst = sorted([t for t in good_tables if t[3] < 0.5], key=lambda t: t[3])
    mid = sorted([t for t in good_tables if 0.5 <= t[3] < 0.85], key=lambda t: t[3])
    good = [t for t in good_tables if t[3] >= 0.85]
    good_en = [t for t in good if gt[t[0]]["page_info"]["page_attribute"].get("language") == LANG_EN]
    good_zh = [t for t in good if gt[t[0]]["page_info"]["page_attribute"].get("language") == LANG_ZH]

    n_added = 0
    for t in worst[:args.tables_worst]:
        n_added += take_table(*t[:3], band="worst")  # noqa: take_table(gi, det_i, cat_i, band)
    print(f"tables worst-band: {n_added}")
    rng.shuffle(mid)
    n_mid = 0
    for t in mid:
        if n_mid >= args.tables_mid:
            break
        if take_table(t[0], t[1], t[2], band="mid"):
            n_mid += 1
    rng.shuffle(good_en); rng.shuffle(good_zh)
    n_en = n_zh = 0
    for t in good_en:
        if n_en >= args.tables_good_en:
            break
        if take_table(t[0], t[1], t[2], band="good-en"):
            n_en += 1
    for t in good_zh:
        if n_zh >= args.tables_good_zh:
            break
        if take_table(t[0], t[1], t[2], band="good-zh"):
            n_zh += 1
    print(f"tables mid/good-en/good-zh: {n_mid}/{n_en}/{n_zh}")

    # -- tables on bad pages (rescue view) ------------------------------------
    bad_pool = []
    for gi, item in enumerate(gt):
        stem = item["page_info"]["image_path"].rsplit(".", 1)[0]
        if stem not in bad_stems:
            continue
        cmap = category_index_map(item, table_of_page(item))
        for det_i, cat_i in cmap.items():
            v = teds_by_stem.get(stem, {}).get(cat_i)
            bad_pool.append((gi, det_i, cat_i, v))
    dropped = [t for t in bad_pool if t[3] is None]
    low = sorted([t for t in bad_pool if t[3] is not None], key=lambda t: t[3])
    n_bad = 0
    for t in dropped[: args.tables_bad]:
        if take_table(t[0], t[1], t[2], band="bad-dropped"):
            n_bad += 1
    for t in low:
        if n_bad >= args.tables_bad:
            break
        if take_table(t[0], t[1], t[2], band="bad-low"):
            n_bad += 1
    print(f"tables bad-page: {n_bad} (dropped {len(dropped)})")

    # -- formulas --------------------------------------------------------------
    good_eqs = []
    for gi, item in enumerate(gt):
        stem = item["page_info"]["image_path"].rsplit(".", 1)[0]
        cmap = category_index_map(item, equation_of_page(item))
        for det_i, cat_i in cmap.items():
            v = cdm_by_stem.get(stem, {}).get(cat_i)
            if v is None:
                continue
            band_tag = "bad" if stem in bad_stems else "good"
            good_eqs.append((gi, det_i, cat_i, v, band_tag))
    eq_worst = sorted([e for e in good_eqs if e[4] == "good" and e[3] < 0.5], key=lambda e: e[3])
    eq_rest = [e for e in good_eqs if e[4] == "good" and e[3] >= 0.5]
    eq_rest_en = [e for e in eq_rest if gt[e[0]]["page_info"]["page_attribute"].get("language") == LANG_EN]
    eq_rest_zh = [e for e in eq_rest if gt[e[0]]["page_info"]["page_attribute"].get("language") == LANG_ZH]
    rng.shuffle(eq_rest_en); rng.shuffle(eq_rest_zh)
    n_fw = n_fr = 0
    half = args.formulas_random // 2
    for e in eq_worst[: args.formulas_worst]:
        if take_table(e[0], e[1], e[2], band="eq-worst", kind="formula"):
            n_fw += 1
    for e in eq_rest_en[:half]:
        if take_table(e[0], e[1], e[2], band="eq-random-en", kind="formula"):
            n_fr += 1
    for e in eq_rest_zh[: half + args.formulas_random % 2]:
        if take_table(e[0], e[1], e[2], band="eq-random-zh", kind="formula"):
            n_fr += 1
    n_fb = 0
    for e in [x for x in good_eqs if x[4] == "bad"][:8]:
        if take_table(e[0], e[1], e[2], band="eq-bad", kind="formula"):
            n_fb += 1
    print(f"formulas worst/random/bad: {n_fw}/{n_fr}/{n_fb}")

    # -- crops, PDFs, mapping, GT subsets --------------------------------------
    gt_by_stem = {item["page_info"]["image_path"].rsplit(".", 1)[0]: (gi, item)
                  for gi, item in enumerate(gt)}
    crop_gt = []
    mapping_pages = []
    pdf_bytes_total = 0
    img_cache: dict[str, Image.Image] = {}

    for s in samples:
        gi, item = gt_by_stem[s["orig_stem"]]
        det = item["layout_dets"][s["det_idx"]]
        if s["orig_stem"] not in img_cache:
            src = root / "dataset" / "images" / item["page_info"]["image_path"]
            img_cache[s["orig_stem"]] = Image.open(src).convert("RGB")
        img = img_cache[s["orig_stem"]]
        if (img.width, img.height) != (item["page_info"]["width"], item["page_info"]["height"]):
            raise SystemExit(f"image size mismatch for {s['orig_stem']}")
        box = crop_box(det["poly"], img.width, img.height)
        if box is None:
            raise SystemExit(f"degenerate crop box for {s['orig_stem']} det{s['det_idx']}")
        x0, y0, x1, y1 = box
        crop = img.crop(box)
        s["crop_box"] = [x0, y0, x1, y1]
        s["crop_size"] = [crop.width, crop.height]
        s["crop_stem"] = f"{s['orig_stem']}_{s['kind']}{s['cat_idx']}"
        png_path = img_dir / f"{s['crop_stem']}.png"
        crop.save(png_path, format="PNG", optimize=True)
        pdf_path = pdf_dir / f"{s['crop_stem']}.pdf"
        pdf_bytes_total += wrap_pdf(png_path, pdf_path)
        crop_gt.append(build_crop_gt(item, s["crop_stem"], det, crop.width, crop.height))
        mapping_pages.append({
            "image_path": f"{s['crop_stem']}.png", "stem": s["crop_stem"],
            "pdf": str(pdf_path.relative_to(root)).replace("\\", "/"),
            "source": str(png_path.relative_to(root)).replace("\\", "/"),
            "width": crop.width, "height": crop.height, "format": "PNG",
            "reencoded": False,
            "source_bytes": png_path.stat().st_size,
            "pdf_bytes": pdf_path.stat().st_size,
        })

    # full-2048 arm: copy the original page PDFs of all sampled stems
    orig_mapping = load_json(root / "pdfs" / "mapping.json")
    pdf_by_stem = {p["stem"]: p for p in orig_mapping["pages"]}
    full_stems = sorted({s["orig_stem"] for s in samples})
    for stem in full_stems:
        src = root / pdf_by_stem[stem]["pdf"]
        dst = full_pdf_dir / src.name
        if not dst.exists():
            dst.write_bytes(src.read_bytes())

    (out / "gt-crops.json").write_text(json.dumps(crop_gt, ensure_ascii=False, indent=1),
                                       encoding="utf-8")
    gt_full = [copy.deepcopy(gt_by_stem[stem][1]) for stem in full_stems]
    (out / "gt-full-2048.json").write_text(json.dumps(gt_full, ensure_ascii=False, indent=1),
                                           encoding="utf-8")
    (out / "stems-full-2048.txt").write_text("\n".join(full_stems) + "\n", encoding="utf-8")
    mapping = {
        "schema_version": 1,
        "gt_path": "crop-probe/gt-crops.json",
        "images_dir": "crop-probe/images",
        "render_dpi": RENDER_DPI,
        "page_count": len(mapping_pages),
        "pages": mapping_pages,
    }
    (out / "mapping.json").write_text(json.dumps(mapping, ensure_ascii=False, indent=1),
                                      encoding="utf-8")

    manifest = {
        "schema_version": 1,
        "set_id": "m4m5-crop-probe",
        "purpose": "M4/M5 crop-reread feasibility probe selection (proposal 2026-11-14)",
        "seed": SEED,
        "bad_stems_n": len(bad_stems),
        "counts": dict(Counter(s["kind"] + ":" + s["band"] for s in samples)),
        "crops": len(samples),
        "full_2048_pages": len(full_stems),
        "samples": samples,
    }
    (out / "manifest.json").write_text(json.dumps(manifest, ensure_ascii=False, indent=1),
                                       encoding="utf-8")
    analysis = root / "reports" / "analysis" / "analysis-m4m5-crop-selection.json"
    analysis.write_text(json.dumps(manifest, ensure_ascii=False, indent=1), encoding="utf-8")

    print(f"crops: {len(samples)} -> {img_dir} / {pdf_dir} ({pdf_bytes_total/1e6:.1f} MB pdf)")
    print(f"full-2048 pages: {len(full_stems)} -> {full_pdf_dir}")
    print(f"manifest: {out/'manifest.json'} (+ {analysis})")
    return 0


# ---------------------------------------------------------------- report ----

def _pair_stats(pairs: list[dict], base_key: str, arm_key: str) -> dict:
    both = [p for p in pairs if p.get(base_key) is not None and p.get(arm_key) is not None]
    deltas = [p[arm_key] - p[base_key] for p in both]
    wins = sum(1 for d in deltas if d > 0.02)
    losses = sum(1 for d in deltas if d < -0.02)
    ties = len(deltas) - wins - losses
    rescue = [p for p in pairs if (p.get(base_key) is None or p[base_key] < 0.3)
              and (p.get(arm_key) or 0) >= 0.5]
    regress = [p for p in both if p[base_key] >= 0.85 and p[arm_key] < p[base_key] - 0.10]
    return {
        "n_pair": len(both),
        "mean_base": round(statistics.mean([p[base_key] for p in both]), 4) if both else None,
        "mean_arm": round(statistics.mean([p[arm_key] for p in both]), 4) if both else None,
        "mean_delta": round(statistics.mean(deltas), 4) if deltas else None,
        "median_delta": round(statistics.median(deltas), 4) if deltas else None,
        "win/loss/tie": f"{wins}/{losses}/{ties}",
        "rescued_n": len(rescue),
        "rescue_pool_n": sum(1 for p in pairs if p.get(base_key) is None or p[base_key] < 0.3),
        "regressed_n": len(regress),
        "goodband_mean_delta": None,
        "missing_arm_n": sum(1 for p in pairs
                             if p.get(base_key) is not None and p.get(arm_key) is None),
    }


def _goodband_delta(pairs: list[dict], arm_key: str, base_key: str) -> float | None:
    vals = [p[arm_key] - p[base_key] for p in pairs
            if p.get(base_key) is not None and p.get(base_key) >= 0.85
            and p.get(arm_key) is not None]
    return round(statistics.mean(vals), 4) if vals else None


def build_cdm_key_index(cdm_path: Path, fres_path: Path) -> dict:
    """(image_path, gt-latex, occurrence-run) -> CDM sample key.

    The per-sample CDM dict (insertion order) and the per-sample result list
    are the same sample enumeration in the same order; zip them and index by
    (page, GT content, run). This aligns GT equation dets to their CDM keys
    WITHOUT replicating the toolkit's sample augmentation (inline/caption/
    table-rescue extraction shifts det ordinals, 2,352 samples != 2,226 dets).
    """
    cdm_items = list(load_json(cdm_path).items())
    fres = load_json(fres_path)
    if len(cdm_items) != len(fres):
        raise SystemExit(f"CDM({len(cdm_items)}) entries != result({len(fres)}) "
                         f"for {cdm_path.name} -- alignment basis broken")
    index = {}
    runs: dict[tuple, int] = {}
    for (key, _val), entry in zip(cdm_items, fres):
        img = key.rsplit("_[", 1)[0]
        content = entry.get("gt", "")
        r = runs.get((img, content), 0)
        runs[(img, content)] = r + 1
        index[(img, content, r)] = key
    return index


def formula_cdm_for(index: dict, cdm: dict, gt_item: dict, sample: dict) -> float | None:
    """Baseline CDM for one sampled equation det, via content alignment."""
    dets = gt_item["layout_dets"]
    latex = dets[sample["det_idx"]].get("latex", "")
    eqs = [i for i, d in enumerate(dets)
           if d.get("category_type") in ("equation_isolated", "equation_semantic")]
    before = eqs[: eqs.index(sample["det_idx"])]
    run = sum(1 for i in before if dets[i].get("latex") == latex)
    key = index.get((sample["orig_image"], latex, run))
    return cdm.get(key) if key is not None else None


def report(args) -> int:
    root: Path = args.benchmark_root
    probe = root / "crop-probe"
    manifest = load_json(probe / "manifest.json")
    gt_all = load_json(root / "dataset" / "OmniDocBench.json")
    gt_by_image = {item["page_info"]["image_path"]: item for item in gt_all}

    landing_teds = load_json(root / "reports" /
                             "omnidocbench-q13-landing-all_quick_match_table_per_table_TEDS.json")
    landing_cdm_path = root / "reports" / (
        "omnidocbench-q13-landing-all_quick_match_display_formula_per_sample_CDM.json")
    landing_fres_path = root / "reports" / (
        "omnidocbench-q13-landing-all_quick_match_display_formula_result.json")
    landing_index = build_cdm_key_index(landing_cdm_path, landing_fres_path)
    landing_cdm = load_json(landing_cdm_path)

    teds_full1024 = {s["crop_stem"]: (landing_teds.get(f"{s['orig_image']}_[{s['cat_idx']}]")
                                      or {}).get("TEDS") for s in manifest["samples"]
                     if s["kind"] == "table"}
    cdm_full1024 = {}
    align_miss = 0
    for s in manifest["samples"]:
        if s["kind"] != "formula":
            continue
        v = formula_cdm_for(landing_index, landing_cdm, gt_by_image[s["orig_image"]], s)
        cdm_full1024[s["crop_stem"]] = v
        align_miss += v is None
    n_f = sum(1 for s in manifest["samples"] if s["kind"] == "formula")
    print(f"formula baseline alignment: {n_f - align_miss}/{n_f} aligned "
          f"({align_miss} unmatched -> rescue pool)")

    arms = {}
    for name in [a.strip() for a in args.arms.split(",") if a.strip()]:
        tpath = root / "reports" / f"{name}_quick_match_table_per_table_TEDS.json"
        cpath = root / "reports" / f"{name}_quick_match_display_formula_per_sample_CDM.json"
        fpath = root / "reports" / f"{name}_quick_match_display_formula_result.json"
        teds = load_json(tpath) if tpath.exists() else {}
        cdm = load_json(cpath) if cpath.exists() else {}
        index = build_cdm_key_index(cpath, fpath) if cpath.exists() and fpath.exists() else {}
        arms[name] = {"teds": teds, "cdm": cdm, "index": index}

    out = {"schema_version": 1, "set_id": "m4m5-crop-probe-report", "arms": {}}
    for name, data in arms.items():
        teds, cdm, index = data["teds"], data["cdm"], data["index"]
        t_samples = [s for s in manifest["samples"] if s["kind"] == "table"]
        e_samples = [s for s in manifest["samples"] if s["kind"] == "formula"]
        t_pairs = []
        for s in t_samples:
            val = teds.get(f"{s['crop_stem']}.png_[0]")
            if isinstance(val, dict):
                val = val.get("TEDS")
            if val is None and name == "m4m5-full-2048":
                val = (teds.get(f"{s['orig_image']}_[{s['cat_idx']}]") or {}).get("TEDS")
            t_pairs.append({"stem": s["crop_stem"], "band": s["band"], "lang": s["lang"],
                            "base": s["landing_teds"], "arm": val})
        e_pairs = []
        for s in e_samples:
            val = cdm.get(f"{s['crop_stem']}.png_[0]")
            if val is None and name == "m4m5-full-2048":
                val = formula_cdm_for(index, cdm, gt_by_image[s["orig_image"]], s)
            e_pairs.append({"stem": s["crop_stem"], "band": s["band"], "lang": s["lang"],
                            "base": cdm_full1024.get(s["crop_stem"]), "arm": val})
        arm_stats = {
            "table": _pair_stats(t_pairs, "base", "arm"),
            "table_goodband_mean_delta": _goodband_delta(t_pairs, "arm", "base"),
            "table_by_band": {},
            "formula": _pair_stats(e_pairs, "base", "arm"),
            "formula_goodband_mean_delta": _goodband_delta(e_pairs, "arm", "base"),
            "formula_by_band": {},
        }
        for band in sorted({s["band"] for s in manifest["samples"]}):
            t_sel = [p for p in t_pairs if p["band"] == band and p.get("base") is not None
                     and p.get("arm") is not None]
            e_sel = [p for p in e_pairs if p["band"] == band and p.get("base") is not None
                     and p.get("arm") is not None]
            arm_stats["table_by_band"][band] = round(
                statistics.mean([p["arm"] - p["base"] for p in t_sel]), 4) if t_sel else None
            arm_stats["formula_by_band"][band] = round(
                statistics.mean([p["arm"] - p["base"] for p in e_sel]), 4) if e_sel else None
        out["arms"][name] = arm_stats

    # verdict vs pre-registered lines
    c1024 = out["arms"].get("m4m5-crop-1024", {})
    verd = {}
    if c1024:
        t = c1024["table"]
        verd["M4_crop1024"] = {
            "mean_dTEDS": t["mean_delta"],
            "goodband_dTEDS": c1024["table_goodband_mean_delta"],
            "bad_rescue": f"{t['rescued_n']}/{t['rescue_pool_n']}",
            "M4_GO": bool(t["mean_delta"] is not None and t["mean_delta"] >= 0.08
                          and (c1024["table_goodband_mean_delta"] or 0) >= -0.02
                          and t["rescue_pool_n"] and
                          t["rescued_n"] / max(1, t["rescue_pool_n"]) >= 0.5),
        }
        f = c1024["formula"]
        worst = [v for k, v in c1024["formula_by_band"].items() if k == "eq-worst"]
        verd["M5_crop1024"] = {
            "mean_dCDM": f["mean_delta"],
            "eqworst_dCDM": worst[0] if worst else None,
            "M5_GO": bool(worst and worst[0] is not None and worst[0] >= 0.05),
        }
    out["verdict"] = verd

    rpt = root / "reports" / "analysis" / "analysis-m4m5-crop-report.json"
    rpt.write_text(json.dumps(out, ensure_ascii=False, indent=1), encoding="utf-8")
    print(json.dumps(out, ensure_ascii=False, indent=1))
    print(f"report: {rpt}")
    return 0


def main(argv=None) -> int:
    args = parse_args(argv)
    if args.stage == "select":
        return select(args)
    return report(args)


if __name__ == "__main__":
    sys.exit(main())
