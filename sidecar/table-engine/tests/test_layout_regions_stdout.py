"""Regression: MuPDF diagnostics must never reach stdout.

The frame protocol owns the worker's stdout (PROTOCOL.md). Before the
``mupdf_display_errors(False)`` fix (2026-12-04), pymupdf forwarded MuPDF
library errors — e.g. ``MuPDF error: syntax error: no XObject subtype
specified`` — to stdout, and one such line corrupted the regions reply on
the OmniDocBench gold composite.

The pollution is only observable on the REAL process stdout (the frame
tests use io.BytesIO channels and cannot see it), so this test runs the
renderer in a subprocess with ``-u`` and inspects the captured stream.

PyMuPDF version note (frozen pin ``1.28.2``): 1.28.2 forwards the errors
(the fix is required); 2.0.x emits nothing either way. The test stays
green on both — the pin keeps shipping behavior deterministic.
"""

import pathlib
import subprocess
import sys

import pytest

pymupdf = pytest.importorskip("pymupdf")

# A drawable page whose only XObject omits /Subtype — exactly the defect
# behind the 'MuPDF error: syntax error: no XObject subtype specified'
# line that corrupted the regions reply on the gold composite.
BROKEN_PDF = (
    b"%PDF-1.4\n"
    b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n"
    b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n"
    b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] "
    b"/Resources << /XObject << /X1 4 0 R >> >> /Contents 5 0 R >> endobj\n"
    b"4 0 obj << /Type /XObject /BBox [0 0 50 50] /Length 4 >> stream\n"
    b"0000\n"
    b"endstream\n"
    b"endobj\n"
    b"5 0 obj << /Length 8 >> stream\n"
    b"/X1 Do\n"
    b"endstream\n"
    b"endobj\n"
    b"trailer << /Root 1 0 R /Size 6 >>\n"
    b"%%EOF\n"
)


def test_mupdf_errors_stay_off_stdout(tmp_path: pathlib.Path) -> None:
    pdf = tmp_path / "broken-xobject.pdf"
    pdf.write_bytes(BROKEN_PDF)
    here = pathlib.Path(__file__).resolve().parents[1]
    code = (
        "import sys; sys.path.insert(0, r'{here}');\n"
        "import numpy, layout_regions;\n"
        "layout_regions.render_page_bgr(r'{pdf}', 0, 96);\n"
        "print('DONE')".format(here=here, pdf=pdf)
    )
    # -u: unbuffered, so the assertion sees exactly what a live scan sees.
    # subprocess (not capsys): MuPDF writes below the Python io layer.
    proc = subprocess.run(
        [sys.executable, "-u", "-c", code],
        capture_output=True,
        cwd=str(here),
    )
    assert proc.returncode == 0, proc.stderr.decode("utf-8", "replace")
    assert b"MuPDF" not in proc.stdout, proc.stdout
    assert b"error" not in proc.stdout.lower(), proc.stdout
    assert proc.stdout.strip().endswith(b"DONE"), proc.stdout
