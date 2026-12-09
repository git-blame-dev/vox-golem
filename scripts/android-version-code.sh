#!/usr/bin/env bash
set -euo pipefail

python3 - "${1:?Android version is required}" <<'PY'
from datetime import date
import re
import sys

version = sys.argv[1]
calendar = re.fullmatch(r'([1-9][0-9]{3})\.([1-9][0-9]?)\.([1-9][0-9]?)-([1-9][0-9]{0,2})', version)
legacy = re.fullmatch(r'(0|[1-9][0-9]{0,3})\.(0|[1-9][0-9]{0,2})\.(0|[1-9][0-9]{0,2})', version)
try:
    if calendar:
        year, month, day, sequence = map(int, calendar.groups())
        elapsed = (date(year, month, day) - date(2000, 1, 1)).days
        code = 1_000_000 + elapsed * 1_000 + sequence
        if elapsed < 0:
            raise ValueError('calendar date precedes the Android version epoch')
    elif legacy:
        major, minor, patch = map(int, legacy.groups())
        code = major * 1_000_000 + minor * 1_000 + patch
    else:
        raise ValueError('expected YYYY.M.D-N or a legacy numeric version')
    if not 0 < code <= 2_100_000_000:
        raise ValueError('version code outside Android bounds')
except ValueError as error:
    raise SystemExit(f'Invalid Android version {version}: {error}')
print(code)
PY
