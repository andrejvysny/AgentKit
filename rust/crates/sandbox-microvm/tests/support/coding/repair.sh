set -eu
cd coding
printf '%s\n' 'def total(a, b):' '    return a + b' > total.py
python3 -I -m py_compile total.py
python3 -B check.py
python3 -I - <<'PY'
from pathlib import Path
from difflib import unified_diff
old, new = (Path(name).read_text().splitlines(True) for name in ("original.py", "total.py"))
patch = "".join(unified_diff(old, new, "a/total.py", "b/total.py"))
Path("repair.patch").write_text(patch)
print(patch, end="")
PY
