set -eu
mkdir coding
cd coding
printf '%s\n' 'def total(a, b):' '    return a - b' > total.py
cp total.py original.py
cat > check.py <<'PY'
from total import total
if total(4, 3) != 7 or total(4, -2) != 2:
    print("incorrect sum")
    raise SystemExit(42)
print("sum verified")
PY
if python3 -B check.py; then exit 1; else test "$?" -eq 42; fi
