"""The Python package on a file pressed here, from the ROOT fixtures rvr's own tests use: the values
read back, their types, and the Arrow, pandas and Parquet forms. Run from this crate's folder,
after `maturin develop`: `python -m unittest discover tests`."""

import fcntl
import functools
import json
import os
import pathlib
import shutil
import subprocess
import tempfile
import threading
import time
import unittest
import weakref
from unittest import mock

import numpy as np

import rowver
from rowver._rowver import rvr

FIXTURES = pathlib.Path(__file__).resolve().parents[2] / "rvr" / "tests" / "fixtures"

SAMPLES = """format = "rvr-samples"
version = 1

[places]

[defaults]

[eras]

[[sample]]
name = "flat"
label = "Flat ntuple"
files = "uproot_flat.root"
tree = "analysis"
metadata = { xsec = 1.5, tag = "a", flag = true }
"""

RECIPE = """format = "rvr-recipe"
version = 1

[define]

[keep]
jets = "nJet >= 1"

[columns]
branches = ["weight", "nJet", "Jet_pt", "isGood"]
ht = "sum(Jet_pt)"

[totals]
sumw = "weight"

[derived]
ht_per_jet = "ht / nJet"
hard_pt = "Jet_pt[Jet_pt > 30]"
"""


def has(module):
    """Whether an optional package is installed and imports."""
    try:
        __import__(module)
        return True
    except ImportError:
        return False


class Pressed(unittest.TestCase):
    """One study pressed once, read by every test."""

    @classmethod
    def setUpClass(cls):
        cls.dir = pathlib.Path(tempfile.mkdtemp(prefix="rowver-py-")) / "flat"
        # Cleanups, unlike tearDownClass, run when setUpClass fails too.
        cls.addClassCleanup(shutil.rmtree, cls.dir.parent)
        cls.dir.mkdir()
        config = mock.patch.dict(os.environ, {"RVR_CONFIG": str(cls.dir.parent / "config")})
        config.start()
        cls.addClassCleanup(config.stop)
        shutil.copy(FIXTURES / "uproot_flat.root", cls.dir)
        (cls.dir / "samples.toml").write_text(SAMPLES)
        (cls.dir / "recipe.toml").write_text(RECIPE)
        for args in (["samples", "resolve", str(cls.dir / "samples.toml")], ["press", str(cls.dir)]):
            if rvr(args) != 0:
                raise RuntimeError(f"rvr {' '.join(args)} failed: its words are above")
        cls.path = cls.dir / "flat.rvr"
        cls.file = rowver.open(cls.path)

    # SPEC 4.5.1, 7.8.1, 11.3, 11.7; FORMAT 5
    def test_the_file_says_what_it_holds(self):
        self.assertIsInstance(rowver.__version__, str)
        self.assertRegex(rowver.__version__, r"^\d+\.\d+\.\d+")
        f = self.file
        self.assertEqual((f.rows, len(f), f.samples), (4, 4, ["flat"]))
        self.assertEqual(f.columns, ["weight", "nJet", "Jet_pt", "isGood", "ht"])
        self.assertEqual(f.sample_columns["xsec"], [1.5])
        # A total: the sum of weight over every event read, before the cut.
        self.assertEqual(f.sample_columns["sumw"], [5.5])
        self.assertNotIn("label", f.sample_columns)
        self.assertEqual(f.labels, ["Flat ntuple"])
        self.assertEqual(f.recipe, RECIPE)
        self.assertEqual(f.study["samples.toml"], SAMPLES)
        self.assertEqual(f.study["samples.lock"], (self.dir / "samples.lock").read_text())
        self.assertIsNone(f.signed_by)
        self.assertEqual(rowver.validate(self.path), (4, 5))

    # SPEC 11.3, 11.4, 11.5; FORMAT 10; RECIPE choosing-members-of-a-list
    def test_derived_columns_are_worked_out_and_read_as_any_other(self):
        f = self.file
        self.assertEqual(f.derived, ["ht_per_jet", "hard_pt"])
        self.assertIn("ht_per_jet", f)
        self.assertIn("2 derived", repr(f))
        np.testing.assert_array_equal(f["ht_per_jet"], f["ht"] / f["nJet"])
        self.assertEqual(f["ht_per_jet"].dtype, np.float64)
        self.assertFalse(f["ht_per_jet"].flags.writeable)
        if has("awkward"):
            import awkward
            self.assertEqual(awkward.to_list(f["hard_pt"]), [[p for p in row if p > 30] for row in awkward.to_list(f["Jet_pt"])])
        f.forget("ht_per_jet")
        self.assertNotIn("ht_per_jet", f._held)
        np.testing.assert_array_equal(f["ht_per_jet"], f["ht"] / f["nJet"])
        f.forget()
        self.assertEqual(f._held, {})

    # SPEC 11.7; FORMAT 10, 12
    def test_validate_works_out_every_derived_column(self):
        # One hex digit of a derived record changed: every stored checksum still holds.
        data = bytearray(self.path.read_bytes())
        at = data.index(b'"sha256":"', data.index(b'"name":"ht_per_jet"')) + len(b'"sha256":"')
        data[at] = ord("0") if data[at] != ord("0") else ord("1")
        changed = self.dir / "changed.rvr"
        changed.write_bytes(data)
        with self.assertRaisesRegex(rowver.Error, r'derived\.columns\["ht_per_jet"\], evaluated here, does not match'):
            rowver.validate(changed)
        changed.unlink()

    # SPEC 4.4.1, 11.4, 11.5; FORMAT 3, 4
    def test_flat_columns_are_numpy_arrays_of_their_kind(self):
        f = self.file
        np.testing.assert_array_equal(f["weight"], [1.0, 0.5, 2.25, 0.75])
        self.assertEqual((f["weight"].dtype, f["nJet"].dtype, f["isGood"].dtype), (np.float64, np.int32, np.bool_))
        np.testing.assert_array_equal(f["entry"], [0, 1, 2, 4])
        np.testing.assert_array_equal(f["sample"], [0, 0, 0, 0])
        values, offsets = f.read(["Jet_pt"])["Jet_pt"]
        np.testing.assert_array_equal(offsets, [0, 3, 7, 10, 11])
        self.assertEqual(values.dtype, np.float32)

    # SPEC 11.4
    def test_arrays_handed_out_cannot_change_what_is_read_later(self):
        weight = self.file["weight"]
        with self.assertRaises(ValueError):
            weight *= 2
        np.testing.assert_array_equal(self.file.read("weight")["weight"][0], [1.0, 0.5, 2.25, 0.75])

    # SPEC 11.4, 11.6
    @unittest.skipUnless(has("awkward"), "needs awkward")
    def test_list_columns_are_awkward_arrays(self):
        pt = self.file["Jet_pt"]
        self.assertEqual(pt.tolist()[0], [65.3125, 19.96875, 16.421875])
        arrays = self.file.arrays()
        self.assertEqual(arrays.fields, ["sample", "entry", *self.file.columns, *self.file.derived])
        self.assertEqual((arrays["sample"].tolist(), arrays["entry"].tolist()), (["flat"] * 4, [0, 1, 2, 4]))
        self.assertEqual(self.file.arrays(["ht", "sample"]).fields, ["sample", "entry", "ht"])

    # SPEC 11.8; FORMAT 7
    def test_a_slice_of_rows_reads_as_the_column_does(self):
        f = self.file
        for name in ["ht", "weight", "isGood", "sample", "entry", "ht_per_jet"]:
            self.assertEqual(f.slice(name, 1, 3).tolist(), f[name][1:3].tolist(), name)
            self.assertEqual(f.slice(name, 2, 2).tolist(), [], name)
        for name in ["ht", "sample", "entry", "ht_per_jet"]:
            for start, stop in [(3, 9), (3, 1), (-1, 2), (-9, 2), (-(2**70), 2), (0, 2**70)]:
                with self.assertRaises(rowver.Error):
                    f.slice(name, start, stop)
        with self.assertRaises(KeyError):
            f.slice("nothing", 0, 1)

    # SPEC 11.8
    def test_a_slice_takes_rows_as_a_list_does(self):
        f = self.file
        whole = f["ht"].tolist()
        self.assertEqual(f.slice("ht").tolist(), whole)
        self.assertEqual(f.slice("ht", 1).tolist(), whole[1:])
        self.assertEqual(f.slice("ht", None, 2).tolist(), whole[:2])
        self.assertEqual(f.slice("ht", -3, -1).tolist(), whole[-3:-1])
        for rows in [slice(None), slice(1, 3), slice(None, None, 2), slice(None, None, -1), slice(3, 0, -2), slice(2, 99), slice(3, 1)]:
            self.assertEqual(f.slice("ht", rows).tolist(), whole[rows], rows)
        self.assertEqual(f.slice("ht", np.int64(-3), np.int64(-1)).tolist(), whole[-3:-1])
        with self.assertRaisesRegex(TypeError, "a slice, or a first and a last row"):
            f.slice("ht", slice(1, 2), 3)
        with self.assertRaisesRegex(rowver.Error, "rows -9 to 2 of ht are asked for, and the file has 4: a negative row counts from its end, back to -4"):
            f.slice("ht", -9, 2)
        with self.assertRaisesRegex(TypeError, "give whole numbers"):
            f.slice("ht", 0.5, 2)

    # SPEC 11.3, 11.4, 11.6, 11.8
    def test_a_sample_column_reads_per_row_and_a_sample_s_rows_alone(self):
        f = self.file
        np.testing.assert_array_equal(f["xsec"], [1.5] * 4)
        self.assertEqual((f["events_read"].dtype, f["events_read"].tolist()), (np.int64, [5] * 4))
        self.assertFalse(f["xsec"].flags.writeable)
        self.assertEqual(f.slice("xsec", 1, 3).tolist(), [1.5, 1.5])
        with self.assertRaisesRegex(rowver.Error, "rows 0 to 9 of xsec are asked for, and the file has 4"):
            f.slice("xsec", 0, 9)
        self.assertEqual((f["tag"].tolist(), f["flag"].dtype, f["ht"][f["flag"]].tolist()), (["a"] * 4, np.bool_, f["ht"].tolist()))
        if has("awkward"):
            self.assertEqual(f.arrays(["ht", "tag", "flag"], sample="flat")["tag"].tolist(), ["a"] * 4)
        self.assertNotIn("xsec", f.read())
        read = f.read(["ht", "sample", "xsec", "ht_per_jet"], sample="flat")
        for name, (values, offsets) in read.items():
            self.assertEqual((values.tolist(), offsets), (f[name].tolist(), None), name)
        with self.assertRaisesRegex(KeyError, "other: not a sample"):
            f.read(["ht"], sample="other")
        if has("pandas"):
            self.assertTrue(f.to_pandas(["ht", "xsec"], sample="flat").equals(f.to_pandas(["ht", "xsec"])))

    # SPEC 11.2, 11.5
    def test_it_says_its_kinds_pickles_as_its_path_and_holds_no_column_itself(self):
        import contextlib
        import io
        import pickle
        import weakref
        f = rowver.open(self.path)
        self.assertEqual({n: f.kinds[n] for n in ["sample", "ht", "Jet_pt", "ht_per_jet", "hard_pt", "xsec"]},
                         {"sample": "i4", "ht": "f4", "Jet_pt": "jagged f4", "ht_per_jet": "f8", "hard_pt": "jagged f4", "xsec": "f8"})
        self.assertEqual(list(f.kinds), f.keys())
        said = io.StringIO()
        with contextlib.redirect_stdout(said):
            f.show()
        lines = said.getvalue().splitlines()
        self.assertEqual((lines[0], len(lines)), (repr(f), 1 + len(f.keys())))
        self.assertRegex(said.getvalue(), r"(?m)^ht_per_jet +f8 += ht / nJet$")
        self.assertRegex(said.getvalue(), r"(?m)^xsec +f8 +one value per sample$")
        again = pickle.loads(pickle.dumps(rowver.open(os.path.relpath(self.path))))
        self.assertEqual((again.path, again.keys()), (os.path.abspath(self.path), f.keys()))
        np.testing.assert_array_equal(again["weight"], f["weight"])
        # A column is one array while anything holds it, and let go with its last holder.
        weight = f["weight"]
        self.assertIs(f["weight"], weight)
        gone = weakref.ref(weight)
        del weight
        self.assertIsNone(gone())
        # A slice of it holds the whole column: asked for again, those bytes, not read anew.
        part = f["weight"][1:3]
        self.assertTrue(np.shares_memory(f["weight"], part))
        weight = f["weight"]
        self.assertIs(f["weight"], weight)
        self.assertFalse(weight.flags.writeable)
        del weight, part
        with self.assertRaisesRegex(KeyError, r"wieght: not a column of .*; did you mean weight\? f.keys\(\) lists every one"):
            f["wieght"]
        with self.assertRaisesRegex(KeyError, "QQQQ: not a column of .*; it has sample, entry, .*xsec"):
            f["QQQQ"]

    # SPEC 11.8
    @unittest.skipUnless(has("awkward"), "needs awkward")
    def test_a_slice_of_a_list_column_is_its_rows(self):
        self.assertEqual(self.file.slice("Jet_pt", 1, 3).tolist(), self.file["Jet_pt"][1:3].tolist())

    # SPEC 11.6
    @unittest.skipUnless(has("pyarrow") and has("pandas"), "needs pyarrow and pandas")
    def test_arrow_pandas_and_parquet_hold_the_same(self):
        import pyarrow.parquet as pq

        table = self.file.to_arrow()
        # Every column when none is named: the derived ones too, worked out.
        self.assertEqual(table.column_names, ["sample", "entry", *self.file.columns, "ht_per_jet", "hard_pt"])
        self.assertEqual(table["sample"].to_pylist(), ["flat"] * 4)
        frame = self.file.to_pandas(["weight", "ht"])
        self.assertEqual(list(frame.columns), ["sample", "entry", "weight", "ht"])
        np.testing.assert_allclose(frame["ht"], [101.703125, 154.046875, 104.46875, 120.5])
        # A list column asked for too changes nothing about the others' types.
        both = self.file.to_pandas(["sample", "weight", "Jet_pt"])
        self.assertEqual(list(both.columns), ["sample", "entry", "weight", "Jet_pt"])
        self.assertEqual((both["weight"].dtype, both["sample"].dtype.name), (np.float64, "category"))
        self.assertEqual(list(both["Jet_pt"][3]), [120.5])
        self.assertEqual(str(table.schema.field("Jet_pt").type), "large_list<item: float>")
        out = self.dir / "flat.parquet"
        self.file.to_parquet(out)
        self.assertTrue(pq.read_table(out).equals(table))

    # SPEC 1.5, 11.2, 11.4; FORMAT 1
    def test_mistakes_are_said_plainly(self):
        with self.assertRaisesRegex(KeyError, "not a column of .*; it has sample, entry, weight"):
            self.file["MET"]
        with self.assertRaisesRegex(rowver.Error, "samples.toml: .*not an .rvr file"):
            rowver.open(self.dir / "samples.toml")
        with self.assertRaisesRegex(FileNotFoundError, "missing.rvr not found: check the path"):
            rowver.open(self.dir / "missing.rvr")
        with self.assertRaisesRegex(rowver.Error, "is a directory, not a file"):
            rowver.open(self.dir)
        self.assertEqual(rowver.Error.__module__, "rowver")

    # SPEC 11.2, 11.3, 11.5, 11.6, 11.7, 11.9
    def test_the_names_it_offers_are_the_ones_it_documents(self):
        public = {n for n in dir(rowver) if not n.startswith("_")}
        self.assertEqual(public, {"Error", "File", "open", "validate", "set_tool", "drop_tool"})
        documented = {"path", "header", "rows", "samples", "labels", "columns", "derived", "sample_columns", "recipe",
                      "study", "signed_by", "holes", "complete", "empty", "tools", "read", "slice", "blocks", "forget", "arrays",
                      "to_arrow", "to_pandas", "to_parquet", "keys", "rows_of", "close", "kinds", "show"}
        self.assertEqual({n for n in dir(self.file) if not n.startswith("_")}, documented)
        self.assertIn("sample", self.file)

    # SPEC 11.3, 11.4
    def test_its_names_are_gone_through_as_a_table_s_and_a_sample_s_rows_are_a_slice(self):
        f = self.file
        names = ["sample", "entry", *f.columns, *f.derived, *f.sample_columns]
        self.assertEqual(f.keys(), names)
        self.assertEqual(f._ipython_key_completions_(), names)
        self.assertEqual({n for n in names if n in f}, set(names))
        self.assertNotIn(["weight"], f)
        # Not iterable: list(f) would make room for len(f), its rows.
        for going in [iter, reversed]:
            with self.assertRaises(TypeError):
                going(f)
        self.assertEqual(f.rows_of("flat"), slice(0, 4))
        np.testing.assert_array_equal(f["weight"][f.rows_of("flat")], f["weight"])
        with self.assertRaisesRegex(KeyError, "other: not a sample of .*; it has flat"):
            f.rows_of("other")
        for asked in [0, ["weight", "ht"], ("weight",)]:
            with self.assertRaisesRegex(TypeError, "takes one column's name"):
                f[asked]
        for asked in [[0], ["weight", b"ht"]]:
            with self.assertRaisesRegex(TypeError, "is not a column's name"):
                f.read(asked)
        for asked in [b"ht", 5]:
            with self.assertRaisesRegex(TypeError, "names no column"):
                f.read(asked)
        with self.assertRaisesRegex(TypeError, "is not a column's name"):
            f.slice(0, 0, 1)

    # SPEC 11.5
    def test_a_closed_file_keeps_its_header_and_the_arrays_it_handed_out(self):
        with rowver.open(self.path) as f:
            weight = f["weight"]
            self.assertIn("weight", f._held)
        self.assertEqual((f._file, f._held), (None, {}))
        np.testing.assert_array_equal(weight, [1.0, 0.5, 2.25, 0.75])
        self.assertEqual((f.rows, f.columns, f.holes, f.empty, f.complete, f.tools, f.read([])), (4, self.file.columns, [], False, True, {}, {}))
        self.assertTrue(repr(f).endswith(", closed>"))
        for read in [lambda: f["weight"], lambda: f["sample"], lambda: f.slice("ht", 0, 1), lambda: f.read()]:
            with self.assertRaisesRegex(rowver.Error, "flat.rvr is closed: open it again with rowver.open"):
                read()
        f.close()

    # SPEC 11.4
    def test_a_file_replaced_by_rename_after_it_was_opened_is_read_as_it_was(self):
        copy, other = self.dir / "renamed.rvr", self.dir / "other.rvr"
        shutil.copy(self.path, copy)
        try:
            f = rowver.open(copy)
            other.write_bytes(b"\x00" * 64 + self.path.read_bytes())
            os.replace(other, copy)
            np.testing.assert_array_equal(f["weight"], [1.0, 0.5, 2.25, 0.75])
            self.assertEqual(len(f["ht_per_jet"]), 4)
        finally:
            copy.unlink()

    # SPEC 1.5, 8.12
    def test_a_header_read_after_a_change_in_place_says_the_file_changed(self):
        copy = self.dir / "header-changed.rvr"
        shutil.copy(self.path, copy)
        try:
            f = rowver.open(copy)
            rowver.set_tool(copy, "my-tool", {"a": 1})
            with self.assertRaisesRegex(rowver.Error, "header-changed.rvr ended unexpectedly \\(truncated or modified while being read\\): reopen or re-copy the file"):
                f._file.header_text
        finally:
            copy.unlink()

    # SPEC 1.5, 11.4; FORMAT 12
    def test_a_file_emptied_after_it_was_opened_says_so(self):
        copy = self.dir / "cut.rvr"
        shutil.copy(self.path, copy)
        try:
            f = rowver.open(copy)
            # Its arrays let go, as rvr empty leaves it: the magic, the header, its length, the magic.
            whole = copy.read_bytes()
            length = int.from_bytes(whole[-12:-8], "little")
            copy.write_bytes(whole[:8] + whole[-12 - length:])
            with self.assertRaisesRegex(rowver.Error, "cut.rvr ended unexpectedly \\(truncated or modified while being read\\): reopen or re-copy the file"):
                f["weight"]
        finally:
            copy.unlink()

    # SPEC 11.3
    def test_a_complete_file_has_no_holes(self):
        self.assertEqual((self.file.complete, self.file.holes), (True, []))

    # SPEC 8.9, 8.10, 11.3; FORMAT 1
    def test_an_empty_file_reads_its_header_and_says_how_to_fill_it(self):
        copy = self.dir / "copy.rvr"
        shutil.copy(self.path, copy)
        try:
            whole = copy.read_bytes()
            self.assertEqual(rvr(["empty", str(copy), "--force"]), 0)
            f = rowver.open(copy)
            self.assertEqual((f.empty, self.file.empty, f.rows, f.columns), (True, False, self.file.rows, self.file.columns))
            self.assertIn(", empty>", repr(f))
            for read in [lambda: f["weight"], lambda: f.slice("weight", 0, 2), lambda: f.slice("weight", slice(None, None, 2))]:
                with self.assertRaisesRegex(rowver.Error, "file is empty .*rvr refill"):
                    read()
            # Asking for no columns gives none, whatever the file.
            self.assertEqual(f.read([]), {})
            self.assertEqual(rvr(["refill", str(copy)]), 0)
            self.assertEqual(copy.read_bytes(), whole)
        finally:
            copy.unlink()


    # SPEC 8.11, 11.9; FORMAT 1, 11
    def test_a_dropped_tool_key_json_cannot_read_is_given_back_as_its_text_the_file_changed(self):
        copy = self.dir / "dropped-text.rvr"
        shutil.copy(self.path, copy)
        whole = copy.read_bytes()
        n = int.from_bytes(whole[-12:-8], "little")

        def written(key, text):
            text = text if isinstance(text, bytes) else text.encode()
            header = whole[-12 - n:-12][:-1] + b',"' + key.encode() + b'":' + text + b"}"
            copy.write_bytes(whole[:-12 - n] + header + len(header).to_bytes(4, "little") + whole[-8:])

        # Deeper than json.loads goes: its text (Python 3.13 reads 9,998 deep; 3.14 as deep as its
        # stack allows, and may read it all); a lone surrogate it reads.
        deep = '{"d":' + "[" * 100_000 + "]" * 100_000 + "}"
        lone = '{"s":"\\ud800 } ] \\" {"}'
        twice = '{"t":{"a":1,"a":2}}'
        try:
            # A key held twice gives each copy; bytes that are not UTF-8 are given as they lie.
            held = ('{"a":1},"two":[1]', ({"a": 1}, [1]))
            raw = b'{"s":"\xff"}'
            cases = [("deep", deep, deep), ("lone", lone, {"s": "\ud800 } ] \" {"}), ("twice", twice, twice), ("two", *held), ("raw", raw, raw)]
            for key, text, given in cases:
                with self.subTest(key=key):
                    written(key, text)
                    with self.assertRaises(rowver.Error):
                        rowver.open(copy)
                    got = rowver.drop_tool(copy, key)
                    if key == "deep" and isinstance(got, dict):
                        # Read whole: walked, as == would go as deep as the lists do.
                        levels, inner = 0, got.get("d")
                        while isinstance(inner, list) and inner:
                            levels, inner = levels + 1, inner[0]
                        self.assertEqual((levels, inner), (99_999, []))
                    else:
                        self.assertEqual(got, given)
                    self.assertEqual(copy.read_bytes(), whole)
            # A whole number of more digits than Python turns into an int opens, as a Decimal.
            import decimal

            digits = "1" * 5000
            written("big", '{"n":' + digits + "}")
            self.assertEqual(rowver.open(copy).header["big"], {"n": decimal.Decimal(digits)})
            self.assertEqual(rowver.drop_tool(copy, "big"), {"n": decimal.Decimal(digits)})
            self.assertEqual(copy.read_bytes(), whole)
            # So does a number past a float, which json.loads would make infinite.
            written("far", '{"x":1e400,"y":-2.5e999,"z":0.5,"u":1e-400,"o":-0.0e5}')
            far = {"x": decimal.Decimal("1e400"), "y": decimal.Decimal("-2.5e999"), "z": 0.5, "u": decimal.Decimal("1e-400"), "o": -0.0}
            self.assertEqual(rowver.open(copy).header["far"], far)
            self.assertEqual(rowver.drop_tool(copy, "far"), far)
            self.assertEqual(copy.read_bytes(), whole)
            # A Decimal NaN raises ValueError, as a float's does; set back, a finite one is written as its digits.
            with self.assertRaises(ValueError):
                rowver.set_tool(copy, "big", {"n": decimal.Decimal("NaN")})
            rowver.set_tool(copy, "big", {"n": decimal.Decimal(digits), "m": [decimal.Decimal("2.5")]})
            self.assertEqual(rowver.open(copy).header["big"], {"n": decimal.Decimal(digits), "m": [2.5]})
            rowver.drop_tool(copy, "big")
            self.assertEqual(copy.read_bytes(), whole)
        finally:
            copy.unlink()

    # SPEC 8.11, 11.9
    def test_set_tool_replaces_a_key_that_keeps_the_file_from_opening_where_it_lies(self):
        copy = self.dir / "set-over.rvr"
        shutil.copy(self.path, copy)
        whole = copy.read_bytes()
        n = int.from_bytes(whole[-12:-8], "little")
        deep = b'{"d":' + b"[" * 70 + b"]" * 70 + b"}"
        header = whole[-12 - n:-12][:-1] + b',"one":' + deep + b',"two":{}}'
        copy.write_bytes(whole[:-12 - n] + header + len(header).to_bytes(4, "little") + whole[-8:])
        try:
            with self.assertRaises(rowver.Error):
                rowver.open(copy)
            rowver.set_tool(copy, "one", {"a": 1})
            self.assertEqual(list(rowver.open(copy).tools.items()), [("one", {"a": 1}), ("two", {})])
            self.assertEqual(rowver.drop_tool(copy, "one"), {"a": 1})
        finally:
            copy.unlink()

    # SPEC 8.11, 8.12, 11.9
    def test_a_tool_key_whose_drop_leaves_a_header_that_would_not_open_is_refused_before_anything_is_written(self):
        copy = self.dir / "drop-refused.rvr"
        shutil.copy(self.path, copy)
        whole = copy.read_bytes()
        n = int.from_bytes(whole[-12:-8], "little")
        deep = b'{"d":' + b"[" * 70 + b"]" * 70 + b"}"
        header = whole[-12 - n:-12][:-1] + b',"one":' + deep + b',"two":' + deep + b"}"
        broken = whole[:-12 - n] + header + len(header).to_bytes(4, "little") + whole[-8:]
        copy.write_bytes(broken)
        stamps = (copy.stat().st_mtime_ns, self.dir.stat().st_mtime_ns)
        try:
            # Without one, two keeps it from opening still: neither the file nor its folder is touched.
            with self.assertRaisesRegex(rowver.Error, "two\\.d\\[0\\].* is nested 65 levels deep"):
                rowver.drop_tool(copy, "one")
            self.assertEqual(copy.read_bytes(), broken)
            self.assertFalse(pathlib.Path(str(copy) + "-journal").exists())
            self.assertEqual((copy.stat().st_mtime_ns, self.dir.stat().st_mtime_ns), stamps)
            # Dropped together, in one change, they give back their objects in turn.
            nested = json.loads(deep)
            self.assertEqual(rowver.drop_tool(copy, "two", "one"), (nested, nested))
            self.assertEqual(copy.read_bytes(), whole)
        finally:
            copy.unlink()

    # SPEC 8.11, 8.12, 11.9; FORMAT 11
    def test_tool_keys_are_set_and_dropped_in_the_file_itself(self):
        copy = self.dir / "tools.rvr"
        shutil.copy(self.path, copy)
        try:
            whole = copy.read_bytes()
            inode = copy.stat().st_ino
            self.assertEqual(rowver.open(copy).tools, {})
            rowver.set_tool(copy, "my-tool", {"note": "μ", "n": [1, 2.5], "none": None})
            self.assertEqual(copy.stat().st_ino, inode)
            f = rowver.open(copy)
            self.assertEqual(f.tools, {"my-tool": {"note": "μ", "n": [1, 2.5], "none": None}})
            self.assertEqual((f.rows, f.columns), (self.file.rows, self.file.columns))
            rowver.set_tool(copy, "my-tool", {})
            self.assertEqual(rowver.open(copy).tools, {"my-tool": {}})
            self.assertEqual(rowver.drop_tool(copy, "my-tool"), {})
            self.assertEqual(copy.read_bytes(), whole)
            with self.assertRaisesRegex(rowver.Error, "has no tool key my-tool"):
                rowver.drop_tool(copy, "my-tool")
            deep = {"d": functools.reduce(lambda inner, _: [inner], range(62), [])}
            for key, value, said in [
                ("my-tool", [1], "^the value given for the tool key my-tool must be one JSON object"),
                ("my-tool", {"a": "\ud800"}, r"^the value given for tool key my-tool is not valid JSON per docs/FORMAT\.md §1"),
                ("my-tool", deep, r"^the value given for tool key my-tool violates docs/FORMAT\.md §1: .* is nested 65 levels deep"),
                ("my-tool", {"n": {"$serde_json::private::Number": "12"}}, r'violates docs/FORMAT\.md §1: \["my-tool"\]\.n\["\$serde_json::private::Number"\] is reserved for JSON numeric representation'),
                ("data", {}, '"data" is a reserved format key, not a tool key'),
                ("my tool", {}, '"my tool" is not a valid tool key name'),
            ]:
                with self.subTest(key=key, value=value), self.assertRaisesRegex(rowver.Error, said):
                    rowver.set_tool(copy, key, value)
            # NaN and infinity are not JSON: json.dumps refuses them, as ValueError.
            for value in (float("nan"), float("-inf")):
                with self.subTest(value=value), self.assertRaises(ValueError):
                    rowver.set_tool(copy, "my-tool", {"a": value})
            self.assertEqual(copy.read_bytes(), whole)
        finally:
            copy.unlink()

    # SPEC 8.12
    def test_a_file_another_program_holds_locked_with_no_journal_beside_it_is_read(self):
        # A writer at its question, or a press planning: the file's lock held, no journal there.
        with open(self.path, "rb") as other:
            fcntl.flock(other, fcntl.LOCK_EX)
            f = rowver.open(self.path)
            self.assertEqual(f["nJet"].tolist(), self.file["nJet"].tolist())
            self.assertEqual(rowver.validate(self.path), (4, 5))

    # SPEC 8.12
    def test_refused_opens_of_a_file_another_thread_holds_leave_no_descriptor_behind(self):
        copy = self.dir / "no-leak.rvr"
        shutil.copy(self.path, copy)
        stop, refused = threading.Event(), {rowver.open: 0, rowver.validate: 0}

        def writer():
            # Each try holds the file for the 100 ms it waits for the lock another program holds, then gives up.
            while not stop.is_set():
                try:
                    rowver.set_tool(copy, "k", {})
                except rowver.Error:
                    pass

        def descriptors():
            return len(os.listdir("/dev/fd"))

        try:
            with open(copy, "rb") as other:
                fcntl.flock(other, fcntl.LOCK_EX)
                before = descriptors()
                thread = threading.Thread(target=writer)
                thread.start()
                try:
                    deadline = time.monotonic() + 60
                    while min(refused.values()) < 1000 and time.monotonic() < deadline:
                        for call in refused:
                            try:
                                call(copy)
                            except rowver.Error as e:
                                refused[call] += "already being updated by another thread" in str(e)
                finally:
                    stop.set()
                    thread.join()
                after = descriptors()
            self.assertGreaterEqual(min(refused.values()), 1000, refused)
            # A leak would be a thousand more, or two.
            self.assertLess(after, before + 50, (before, after))
        finally:
            copy.unlink()

    # SPEC 8.12, 11.2; FORMAT 12
    def test_a_file_a_change_to_which_was_cut_short_is_refused_until_rvr_puts_it_back(self):
        copy = self.dir / "cut-short.rvr"
        shutil.copy(self.path, copy)
        beside = pathlib.Path(str(copy) + "-journal")
        try:
            beside.write_bytes(b"a change cut short")
            with self.assertRaisesRegex(rowver.Error, r"-journal behind: run any rvr command on the file to roll it back"):
                rowver.open(copy)
            with self.assertRaisesRegex(rowver.Error, "incomplete update"):
                rowver.validate(copy)
            # A writer puts it back first: a journal that does not check out was written before the file was touched.
            rowver.set_tool(copy, "my-tool", {})
            self.assertFalse(beside.exists())
            self.assertEqual(rowver.open(copy).tools, {"my-tool": {}})
        finally:
            copy.unlink()
            beside.unlink(missing_ok=True)


class Holed(unittest.TestCase):
    """A sample of two files, one deleted after the lock was written: a file with one hole."""

    # SPEC 5.1.6, 7.3.1, 7.3.2, 7.3.3, 7.3.4, 11.3; FORMAT 5, 6.2
    def test_the_hole_says_which_entries_of_which_file_and_why(self):
        dir = pathlib.Path(tempfile.mkdtemp(prefix="rowver-py-")) / "holed"
        dir.mkdir()
        try:
            self.enterContext(mock.patch.dict(os.environ, {"RVR_CONFIG": str(dir.parent / "config")}))
            for name in ("flat_a.root", "flat_b.root"):
                shutil.copy(FIXTURES / "uproot_flat.root", dir / name)
            (dir / "samples.toml").write_text(SAMPLES.replace("uproot_flat.root", "flat_*.root"))
            (dir / "recipe.toml").write_text(RECIPE)
            assert rvr(["samples", "resolve", str(dir / "samples.toml")]) == 0
            (dir / "flat_b.root").unlink()
            self.assertEqual(rvr(["press", str(dir)]), 3)
            f = rowver.open(dir / "holed.rvr")
            self.assertFalse(f.complete)
            [hole] = f.holes
            self.assertEqual((hole["sample"], hole["entries"], hole["kind"]), ("flat", (0, 5), "gone"))
            self.assertTrue(hole["file"].endswith("flat_b.root") and "no longer exists" in hole["why"])
            self.assertEqual(f.sample_columns["events_missing"], [5])
        finally:
            shutil.rmtree(dir.parent)


class Blocks(unittest.TestCase):
    """A file of two samples and several chunks of 1,024 rows, read a block of rows at a time."""

    @classmethod
    def setUpClass(cls):
        cls.dir = pathlib.Path(tempfile.mkdtemp(prefix="rowver-py-")) / "blocks"
        cls.addClassCleanup(shutil.rmtree, cls.dir.parent)
        cls.dir.mkdir()
        config = mock.patch.dict(os.environ, {"RVR_CONFIG": str(cls.dir.parent / "config")})
        config.start()
        cls.addClassCleanup(config.stop)
        for name in ("runs.root", "copy.root"):
            shutil.copy(FIXTURES / "runs.root", cls.dir / name)
        sample = '[[sample]]\nname = "{}"\nfiles = {}\ntree = "Events"\nmetadata = {{ xsec = {} }}\n'
        (cls.dir / "samples.toml").write_text(
            'format = "rvr-samples"\nversion = 1\n\n[places]\n\n[defaults]\n\n[eras]\n\n'
            + sample.format("both", '["runs.root", "copy.root"]', 1.5) + "\n" + sample.format("one", '"runs.root"', 2.5))
        (cls.dir / "recipe.toml").write_text(
            'format = "rvr-recipe"\nversion = 1\nchunk_rows = 1024\n\n[define]\n\n[keep]\nsome = "nJet >= 1"\n\n'
            '[columns]\nbranches = ["event", "Jet_pt", "Jet_eta", "MET"]\nht = "sum(Jet_pt)"\n\n[totals]\n\n'
            '[derived]\nratio = "ht / MET"\n')
        for args in (["samples", "resolve", str(cls.dir / "samples.toml")], ["press", str(cls.dir)]):
            if rvr(args) != 0:
                raise RuntimeError(f"rvr {' '.join(args)} failed: its words are above")
        cls.file = rowver.open(cls.dir / "blocks.rvr")

    # SPEC 11.10; FORMAT 7
    def test_blocks_are_whole_chunks_that_hold_each_column_s_rows(self):
        f = self.file
        lists = ["Jet_pt", "Jet_eta"] if has("awkward") else []
        names = ["sample", "entry", "MET", *lists, "ratio", "xsec"]
        whole = {name: f[name] for name in names}
        chunks = f._file.chunks()
        self.assertGreater(len(chunks), 3)
        for rows in (1, 1024, 2048, 2500, 10**9):
            blocks = list(f.blocks(names, rows=rows))
            # The blocks are the file's rows, in order, each cut where chunks are.
            self.assertEqual([b.rows.start for b in blocks] + [f.rows], [0] + [b.rows.stop for b in blocks], rows)
            self.assertLessEqual({edge for b in blocks for edge in (b.rows.start, b.rows.stop)}, {edge for chunk in chunks for edge in chunk})
            for block in blocks:
                self.assertEqual(list(block), names)
                self.assertLessEqual(block.rows.stop - block.rows.start, max(rows, 1024))
                for name in names:
                    self.assertEqual(block[name].tolist(), whole[name][block.rows].tolist(), (name, block.rows))
        # No more than a chunk to a block gives each chunk; room for every row, one block.
        self.assertEqual([(b.rows.start, b.rows.stop) for b in f.blocks(["MET"], rows=1)], chunks)
        self.assertEqual([b.rows for b in f.blocks(["MET"], rows=f.rows)], [slice(0, f.rows)])
        # One sample's rows alone, and every stored and derived column when none is named.
        self.assertEqual([b.rows.start for b in f.blocks(["MET"], rows=1, sample="one")], [c[0] for c in chunks if c[0] >= f.rows_of("one").start])
        self.assertEqual(np.concatenate([b["xsec"] for b in f.blocks(["xsec"], sample="one")]).tolist(), [2.5] * len(f["MET"][f.rows_of("one")]))
        if lists:
            first = next(f.blocks())
            self.assertEqual(list(first), f.columns + f.derived)
            # List columns of the same lists hold one offsets array in a block too.
            self.assertTrue(np.shares_memory(first["Jet_pt"].layout.offsets.data, first["Jet_eta"].layout.offsets.data))

    # SPEC 11.8
    def test_a_stepped_slice_reads_the_chunks_that_hold_its_rows_and_holds_no_others(self):
        f = self.file
        names = ["entry", "MET", "ratio", "xsec", *(["Jet_pt"] if has("awkward") else [])]
        whole = {name: f[name].tolist() for name in names}
        last = f.rows - 1
        for rows in [slice(None, None, 2), slice(None, None, -3), slice(5, None, 1000), slice(None, None, 1500),
                     slice(last, 1023, -1024), slice(1023, 1026, 2), slice(100, 3000, 7), slice(last, None, 5), slice(2, 1, 3)]:
            for name in names:
                self.assertEqual(f.slice(name, rows).tolist(), whole[name][rows], (name, rows))
        # Read a run of chunks at a time, however few rows that is.
        for most in (1, 2048):
            self.assertEqual(f._stepped("MET", range(1, f.rows, 2), most).tolist(), whole["MET"][1::2])
        # What is given holds no row besides its own, and is not to be written.
        part = f.slice("MET", slice(None, None, 1500))
        self.assertTrue(part.base is None and not part.flags.writeable)
        # Rows two chunks apart: a row of each chunk that holds one is read, and no other chunk.
        with mock.patch.object(f, "_parts", wraps=f._parts) as read:
            f.slice("MET", slice(None, None, 2048))
        self.assertEqual([call.args for call in read.call_args_list], [(["MET"], row, row + 1) for row in range(0, f.rows, 2048)])

    # SPEC 11.10
    def test_blocks_refuse_what_they_cannot_read_when_asked(self):
        f = self.file
        with self.assertRaisesRegex(KeyError, "did you mean MET"):
            f.blocks(["MTE"])
        with self.assertRaisesRegex(KeyError, "other: not a sample"):
            f.blocks(["MET"], sample="other")
        with self.assertRaisesRegex(TypeError, "give a whole number of rows"):
            f.blocks(["MET"], rows=1.5)
        with self.assertRaisesRegex(ValueError, "blocks of 0 rows are asked for: give 1 or more"):
            f.blocks(["MET"], rows=0)
        # A list column without Awkward is refused when asked, not at the first block.
        with mock.patch.object(rowver, "_needs", side_effect=ImportError("a list column needs awkward")), self.assertRaisesRegex(ImportError, "needs awkward"):
            f.blocks(["MET", "Jet_pt"])
        # A block let go of is freed before the next is read; a file closed between two blocks says so at the next.
        again = rowver.open(f.path)
        blocks = again.blocks(["MET"], rows=1)
        held, parts, freed = weakref.ref(next(blocks)["MET"]), again._parts, []
        with mock.patch.object(again, "_parts", side_effect=lambda *asked: (freed.append(held() is None), parts(*asked))[1]):
            next(blocks)
        self.assertEqual(freed, [True])
        again.close()
        with self.assertRaisesRegex(rowver.Error, "is closed"):
            next(blocks)


class Command(unittest.TestCase):
    """The rvr command the package installs."""

    # SPEC 5.1.3, 5.1.6, 11.1
    def test_an_argument_that_is_not_utf8_is_wrong_use(self):
        import sys

        from rowver import _cli

        # rvr writes to the process's standard error itself: caught at its file descriptor.
        with tempfile.TemporaryFile() as said, mock.patch.object(sys, "argv", ["rvr", "validate", "caf\udce9.rvr"]):
            kept = os.dup(2)
            os.dup2(said.fileno(), 2)
            try:
                with self.assertRaises(SystemExit) as stopped:
                    _cli.main()
            finally:
                os.dup2(kept, 2)
                os.close(kept)
            said.seek(0)
            self.assertEqual(stopped.exception.code, 2)
            self.assertIn(b"is not UTF-8 text", said.read())

CORPUS = pathlib.Path(__file__).resolve().parents[3] / "tests" / "conformance" / "rvr"


def zstd():
    """A zstd decompressor: 3.14's compression.zstd, the zstandard package, or the zstd command;
    None when there is none."""
    try:
        from compression import zstd as module
        return module.decompress
    except ImportError:
        pass
    try:
        import zstandard
        return lambda data: zstandard.ZstdDecompressor().decompress(data, max_output_size=1 << 30)
    except ImportError:
        pass
    command = shutil.which("zstd")
    if command:
        return lambda data: subprocess.run([command, "-d", "-c"], input=data, capture_output=True, check=True).stdout
    return None


def decoded(column):
    """A column of the corpus's manifest as the numbers its values are: floats from their bits."""
    kind = column["kind"]
    if kind in ("f4", "f8"):
        return np.array([int(v, 16) for v in column["values"]], dtype="u4" if kind == "f4" else "u8").view(kind)
    return np.array(column["values"], dtype="?" if kind == "b1" else kind)


class Trusting(unittest.TestCase):
    def test_a_read_leaves_a_chunks_sha256_to_validate_and_refuses_a_frame_that_changed(self):
        """FORMAT 12: a chunk whose lanes changed places still has whole frames, so a read hands
        its values on and validate refuses it; a frame whose bytes changed is refused by a read."""
        with tempfile.TemporaryDirectory(prefix="rowver-py-") as folder:
            whole = (CORPUS / "valid" / "fixture.rvr").read_bytes()
            with rowver.open(CORPUS / "valid" / "fixture.rvr") as f:
                record = next(c for c in f.header["data"]["cols"] if c["name"] == "nlep")
                before = f["nlep"].tolist()
            # The array from byte 8 + at: chunk 0's four lane frames, the other chunk's, then a
            # table of four lane sizes and a SHA-256 per chunk.
            start, end = 8 + record["at"], 8 + record["at"] + record["size"]
            table = end - 2 * (4 * 8 + 32)
            first, second = (int.from_bytes(whole[table + 8 * lane:table + 8 * lane + 8], "little") for lane in (0, 1))
            lanes = whole[start:start + first], whole[start + first:start + first + second]
            self.assertNotEqual(*lanes)
            swapped = bytearray(whole)
            swapped[start:start + first + second] = lanes[1] + lanes[0]
            swapped[table:table + 16] = whole[table + 8:table + 16] + whole[table:table + 8]
            path = pathlib.Path(folder) / "swapped.rvr"
            path.write_bytes(swapped)
            with rowver.open(path) as f:
                self.assertNotEqual(f["nlep"].tolist(), before)
            with self.assertRaisesRegex(rowver.Error, "chunk data SHA-256 mismatch against chunk table"):
                rowver.validate(path)
            damaged = bytearray(whole)
            damaged[start + first - 1] ^= 1
            path.write_bytes(damaged)
            with rowver.open(path) as f, self.assertRaisesRegex(rowver.Error, "content checksum"):
                f["nlep"]


class Conformance(unittest.TestCase):
    """The conformance corpus (tests/conformance/rvr), read through the Python package."""

    def check(self, lists):
        """Every valid file of the corpus reads as its manifest says: its flat columns, or its list ones."""
        manifest = json.loads((CORPUS / "manifest.json").read_text())
        for entry in manifest["valid"]:
            want = entry["contents"]
            with self.subTest(entry["file"]):
                f = rowver.open(str(CORPUS / entry["file"]))
                self.assertEqual((f.rows, f.empty), (want["rows"], want["empty"]))
                self.assertEqual(f.signed_by is not None, entry["signed"])
                self.assertEqual(rowver.validate(str(CORPUS / entry["file"]))[0], want["rows"])
                if want["empty"]:
                    continue
                self.assertEqual(f["sample"].tolist(), want["sample"])
                # Each sample's rows are the slice rows_of gives, in the order of the samples.
                every = range(f.rows)
                self.assertEqual([at for at, name in enumerate(f.samples) for _ in every[f.rows_of(name)]], want["sample"])
                self.assertEqual(f["entry"].tolist(), want["entry"])
                for name, column in want["columns"].items():
                    if ("offsets" in column) != lists:
                        continue
                    values = f[name]
                    if lists:
                        import awkward as ak
                        self.assertEqual(ak.num(values).tolist(), np.diff(column["offsets"]).tolist(), name)
                        values = ak.to_numpy(ak.flatten(values))
                    got = np.asarray(values)
                    self.assertEqual(got.dtype, decoded(column).dtype, name)
                    # Bit for bit, NaN payloads and signed zeros included.
                    self.assertEqual(got.tobytes(), decoded(column).tobytes(), name)

    # SPEC 11.2, 11.3, 11.4, 11.7; FORMAT 12
    def test_every_valid_file_of_the_corpus_reads_as_its_manifest_says(self):
        self.check(lists=False)

    # SPEC 11.4; FORMAT 12
    @unittest.skipUnless(has("awkward"), "needs awkward")
    def test_every_list_column_of_the_corpus_reads_as_its_manifest_says(self):
        self.check(lists=True)

    # FORMAT 4, 7
    def test_list_columns_of_the_same_lists_are_handed_one_offsets_array(self):
        f = rowver.open(str(CORPUS / "valid" / "generated-shared.rvr"))
        lists = [c for c in f.header["data"]["cols"] if c["kind"] == "jagged"]
        a, b, c = (c["name"] for c in lists[:3])
        self.assertEqual(lists[0]["offsets"], lists[1]["offsets"])
        # Read together or one after another, the two hold the same array; the third its own.
        read = f.read([a, c])
        self.assertIs(f.read([b])[b][1], read[a][1])
        self.assertIsNot(read[c][1], read[a][1])
        g = rowver.open(f.path)
        both = g.read([a, b])
        self.assertIs(both[a][1], both[b][1])
        np.testing.assert_array_equal(both[a][1], read[a][1])
        # Let go of, it is read again.
        offsets = both[a][1].copy()
        del both
        g.forget()
        np.testing.assert_array_equal(g.read([b])[b][1], offsets)

    # FORMAT 12
    @unittest.skipUnless(zstd(), "no zstd here: Python 3.14, the zstandard package, or the zstd command")
    def test_every_case_of_the_corpus_has_its_verdict(self):
        manifest = json.loads((CORPUS / "manifest.json").read_text())
        packed = zstd()((CORPUS / "cases.zst").read_bytes())
        with tempfile.TemporaryDirectory() as folder:
            for n, case in enumerate(manifest["cases"]):
                path = os.path.join(folder, f"{n}.rvr")
                with open(path, "wb") as out:
                    out.write(packed[case["at"]:case["at"] + case["size"]])
                if case.get("journal"):
                    pathlib.Path(path + "-journal").write_bytes(b"a change cut short")
                with self.subTest(case["rule"]):
                    if case["verdict"] == "opening":
                        self.assertRaises(rowver.Error, rowver.open, path)
                    else:
                        rowver.open(path)
                        if case["verdict"] == "full":
                            self.assertRaises(rowver.Error, rowver.validate, path)
                        else:
                            rowver.validate(path)


if __name__ == "__main__":
    unittest.main()
