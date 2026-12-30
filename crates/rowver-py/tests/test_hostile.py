"""Edge-case and hostile-input tests for the `rowver` Python package: zero-row files, truncated or
corrupted files, invalid headers, and missing optional dependencies. Uses fixtures from the
conformance corpus. Run from `crates/rowver-py` after `maturin develop`:
`python -m unittest discover tests`."""

import json
import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import numpy as np

import rowver

try:
    import awkward
except ImportError:
    awkward = None
try:
    import pandas
except ImportError:
    pandas = None
try:
    import pyarrow
except ImportError:
    pyarrow = None

VALID = pathlib.Path(__file__).resolve().parents[3] / "tests" / "conformance" / "rvr" / "valid"


def parts(whole):
    """Split raw `.rvr` bytes into `(prefix_and_arrays, parsed_header_dict)`."""
    length = int.from_bytes(whole[-12:-8], "little")
    return whole[:-12 - length], json.loads(whole[-12 - length:-12])


def framed(arrays, header):
    """Assemble raw `.rvr` bytes from `arrays` (including leading magic) and a `header` dict."""
    text = json.dumps(header, ensure_ascii=False, separators=(",", ":")).encode()
    return arrays + text + len(text).to_bytes(4, "little") + arrays[:8]


class NoRows(unittest.TestCase):
    """Zero-row files: every read API returns empty arrays with the expected dtypes and schemas."""

    @classmethod
    def setUpClass(cls):
        cls.file = rowver.open(VALID / "fixture-rowless-derived.rvr")
        cls.flat = [name for name, kind in cls.file.kinds.items() if not kind.startswith("jagged")]
        cls.lists = [name for name, kind in cls.file.kinds.items() if kind.startswith("jagged")]

    # SPEC 11.3, 11.4, 11.8; FORMAT 3, 7
    def test_every_column_reads_as_no_values_of_its_kind(self):
        f = self.file
        self.assertEqual((f.rows, len(f), f.empty, f.complete), (0, 0, False, True))
        self.assertTrue(self.flat and self.lists and f.derived)
        self.assertEqual({name: f.rows_of(name) for name in f.samples}, dict.fromkeys(f.samples, slice(0, 0)))
        dtypes = {"b1": "bool", "text": "object"}
        for name, (values, offsets) in f.read(f.keys()).items():
            kind = f.kinds[name].removeprefix("jagged ")
            self.assertEqual((values.tolist(), values.dtype), ([], np.dtype(dtypes.get(kind, kind))), name)
            self.assertFalse(values.flags.writeable, name)
            self.assertEqual(None if offsets is None else offsets.tolist(), [0] if name in self.lists else None, name)
        for name in self.flat:
            self.assertEqual(f[name].tolist(), [], name)
            for rows in [slice(None), slice(None, None, -1), slice(None, None, 3), slice(5, 9)]:
                self.assertEqual(f.slice(name, rows).tolist(), [], (name, rows))
            self.assertEqual(f.slice(name).tolist(), [], name)
        for start, stop in [(0, 1), (1, 1), (-1, 0)]:
            with self.assertRaisesRegex(rowver.Error, "the file has 0"):
                f.slice("MET", start, stop)

    # SPEC 11.10
    def test_it_has_no_blocks(self):
        self.assertEqual(list(self.file.blocks(self.flat)), [])
        self.assertEqual(list(self.file.blocks(self.flat, rows=1, sample=self.file.samples[0])), [])

    # SPEC 11.4, 11.6, 11.8
    @unittest.skipIf(awkward is None, "needs awkward")
    def test_its_lists_are_awkward_arrays_of_no_lists(self):
        for name in self.lists:
            whole = self.file[name]
            self.assertEqual((len(whole), whole.ndim), (0, 2), name)
            self.assertEqual(self.file.slice(name, slice(None, None, 2)).tolist(), [], name)
        arrays = self.file.arrays()
        self.assertEqual((len(arrays), arrays.fields), (0, ["sample", "entry", *self.file.columns, *self.file.derived]))

    # SPEC 11.6
    @unittest.skipIf(pyarrow is None or pandas is None, "needs pyarrow and pandas")
    def test_its_tables_keep_every_column_and_its_type(self):
        import pyarrow.parquet

        names = ["sample", "entry", *self.file.columns, *self.file.derived]
        table = self.file.to_arrow()
        self.assertEqual((table.num_rows, table.column_names), (0, names))
        frame = self.file.to_pandas()
        self.assertEqual((len(frame), list(frame.columns)), (0, names))
        self.assertEqual(list(frame["sample"].cat.categories), self.file.samples)
        with tempfile.TemporaryDirectory(prefix="rowver-py-") as folder:
            path = pathlib.Path(folder) / "none.parquet"
            self.file.to_parquet(path)
            self.assertEqual(pyarrow.parquet.read_table(path).schema.types, table.schema.types)


class Damaged(unittest.TestCase):
    """Truncated, tampered, or malformed `.rvr` files must be rejected with `rowver.Error`."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory(prefix="rowver-py-")
        self.addCleanup(folder.cleanup)
        self.path = pathlib.Path(folder.name) / "damaged.rvr"
        self.whole = (VALID / "fixture-signed.rvr").read_bytes()

    def refused(self, contents):
        """Write `contents` to `self.path`, assert `rowver.open` raises `rowver.Error` naming the file, and return the message."""
        self.path.write_bytes(contents)
        with self.assertRaises(rowver.Error) as refused:
            rowver.open(self.path)
        said = str(refused.exception)
        self.assertIn("damaged.rvr", said)
        return said

    # SPEC 1.5, 11.2; FORMAT 1
    def test_a_file_cut_short_or_added_to_does_not_open(self):
        lengths = {*range(24), *range(24, len(self.whole), 97), *range(len(self.whole) - 24, len(self.whole))}
        for length in sorted(lengths):
            with self.subTest(length=length):
                self.refused(self.whole[:length])
        # Concatenating the file with itself preserves the trailing footer, but leaves unreferenced bytes before the second header.
        for added in [b"\n", b"\0" * 8, self.whole]:
            with self.subTest(added=len(added)):
                self.refused(self.whole + added)

    # SPEC 11.2, 11.3; FORMAT 9
    def test_a_header_changed_after_signing_does_not_open(self):
        arrays, header = parts(self.whole)
        self.path.write_bytes(self.whole)
        self.assertEqual(rowver.open(self.path).signed_by, header["signature"]["key"])
        header["made"]["by"] += "."
        self.assertIn("made.sha256", self.refused(framed(arrays, header)))
        arrays, header = parts(self.whole)
        digits = header["signature"]["ed25519"]
        header["signature"]["ed25519"] = digits[:10] + ("0" if digits[10] != "0" else "1") + digits[11:]
        self.assertIn("signature", self.refused(framed(arrays, header)))

    # SPEC 11.2; FORMAT 1, 3, 4
    def test_counts_and_places_past_what_the_file_holds_do_not_open(self):
        _, header = parts(self.whole)
        self.assertEqual(header["data"]["cols"][1]["name"], "MET")
        for value in [2**63 - 1, 2**64 - 1, 2**64, 10**40, -1, 1.5, "5", None]:
            for change in [
                lambda data: data.update(rows=value),
                lambda data: data["samples"][0].update(rows=value),
                lambda data: data["cols"][1].update(at=value),
                lambda data: data["cols"][1].update(size=value),
            ]:
                arrays, header = parts(self.whole)
                change(header["data"])
                with self.subTest(value=value):
                    self.refused(framed(arrays, header))

    # SPEC 11.2; FORMAT 4
    def test_lists_of_lists_which_no_column_holds_do_not_open(self):
        arrays, header = parts(self.whole)
        at, column = next((n, c) for n, c in enumerate(header["data"]["cols"]) if c["kind"] == "jagged")
        for depth in (1, 5, 50):
            nested = column
            for _ in range(depth):
                nested = {**column, "content": nested}
            header["data"]["cols"][at] = nested
            with self.subTest(depth=depth):
                self.assertIn(column["name"], self.refused(framed(arrays, header)))

    # SPEC 11.4, 11.7; FORMAT 7
    def test_a_damaged_frame_is_refused_when_its_rows_are_read_and_others_read_still(self):
        _, header = parts(self.whole)
        met = next(c for c in header["data"]["cols"] if c["name"] == "MET")
        damaged = bytearray(self.whole)
        damaged[8 + met["at"] + 8] ^= 0xFF
        self.path.write_bytes(damaged)
        f = rowver.open(self.path)
        for read in [lambda: f["MET"], lambda: f.slice("MET", 0, 1), lambda: f.read(), lambda: list(f.blocks(["MET"]))]:
            with self.assertRaisesRegex(rowver.Error, "MET"):
                read()
        with rowver.open(VALID / "fixture-signed.rvr") as whole:
            self.assertEqual(f["entry"].tolist(), whole["entry"].tolist())
        with self.assertRaisesRegex(rowver.Error, "MET"):
            rowver.validate(self.path)


class WithoutOptionalPackages(unittest.TestCase):
    """NumPy alone reads every column; operations requiring optional packages raise a clear ImportError."""

    def setUp(self):
        # Setting entries to None in sys.modules simulates uninstalled optional dependencies.
        missing = mock.patch.dict(sys.modules, {"awkward": None, "pandas": None, "pyarrow": None})
        missing.start()
        self.addCleanup(missing.stop)
        self.file = rowver.open(VALID / "fixture.rvr")

    # SPEC 11.4, 11.6, 11.10
    def test_what_needs_a_package_names_it(self):
        f = self.file
        jagged = next(name for name, kind in f.kinds.items() if kind.startswith("jagged"))
        for package, call in [
            ("awkward", lambda: f[jagged]),
            ("awkward", lambda: f.slice(jagged, 0, 1)),
            ("awkward", lambda: f.slice(jagged, slice(None, None, 2))),
            ("awkward", lambda: f.blocks([jagged])),
            ("awkward", lambda: f.arrays()),
            ("pandas", lambda: f.to_pandas()),
            ("pyarrow", lambda: f.to_arrow()),
            ("pyarrow", lambda: f.to_parquet("not-written.parquet")),
        ]:
            with self.assertRaisesRegex(ImportError, f"needs {package}: pip install {package}"):
                call()
        self.assertFalse(pathlib.Path("not-written.parquet").exists())

    # SPEC 11.4
    def test_every_column_reads_as_numpy_arrays(self):
        read = self.file.read()
        self.assertEqual(list(read), self.file.columns + self.file.derived)
        for name, (values, offsets) in read.items():
            self.assertIsInstance(values, np.ndarray, name)
            if offsets is not None:
                self.assertEqual((len(offsets), offsets[0], offsets[-1]), (len(self.file) + 1, 0, len(values)), name)
        self.assertEqual(len(self.file["MET"]), len(self.file))
        [block] = self.file.blocks(["MET"], sample=self.file.samples[0])
        self.assertEqual(len(block["MET"]), block.rows.stop - block.rows.start)

    # SPEC 11.1
    def test_the_package_imports_none_of_them_itself(self):
        code = "import sys, rowver; print([m for m in ('awkward', 'pandas', 'pyarrow') if m in sys.modules])"
        done = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, check=True)
        self.assertEqual(done.stdout.strip(), "[]")


if __name__ == "__main__":
    unittest.main()
