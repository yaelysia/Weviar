import sys
sys.path.insert(0, "src")
from value import value
actual = value()
assert actual == 2, f"expected value() == 2, actual == {actual}"
print("SMOKE_VALIDATION_OK")
