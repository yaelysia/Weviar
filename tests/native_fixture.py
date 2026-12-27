"""Use the compiled ABI from this checkout, independent of a local installation."""
from pathlib import Path
import unittest
from unittest.mock import patch

import wevia_native_system as native


def release_library():
    root = Path(__file__).resolve().parents[1]
    return native.bind(root / 'terminal-prototype/target/release' / native.LIBRARY_NAME)


class NativeLibraryTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.lib = release_library()

    def setUp(self):
        bound = patch.object(native, 'library', return_value=self.lib)
        bound.start()
        self.addCleanup(bound.stop)
