from __future__ import annotations

import sys
from pathlib import Path

# src-layout package: make it importable without an editable install so the
# suite runs offline with nothing but pytest available.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
