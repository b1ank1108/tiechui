#!/usr/bin/env python3
"""Permission oracle runner. Python 3.10+, standard library only."""
from pathlib import Path
import sys

sys.dont_write_bytecode = True
_SCRIPTS_DIR = str(Path(__file__).resolve().parent)
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from permission_oracle.cli import main

if __name__ == "__main__":
    raise SystemExit(main())
