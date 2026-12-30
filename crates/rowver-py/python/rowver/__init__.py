"""Read `.rvr` files into NumPy arrays, Awkward arrays (for jagged columns), Arrow tables,
pandas DataFrames, or Parquet. The `rvr` CLI is bundled with this package.

    import rowver
    f = rowver.open("study.rvr")
    f["MET"]                 # NumPy array, one value per row
    f["Jet_pt"]              # Awkward array, one list per row
    f.to_pandas()            # all columns, with sample and entry columns first
    f.blocks(["MET"])        # iterate row blocks for files too large to hold in RAM
    f.show()                 # print every readable column name and its kind
"""

import decimal as _decimal
import difflib as _difflib
import json as _json
import math as _math
import operator as _operator
import os as _os
import uuid as _uuid
import weakref as _weakref

import numpy as _np

from ._rowver import Error, __version__
from ._rowver import File as _File
from ._rowver import drop_tool as _drop_tool
from ._rowver import set_tool as _set_tool
from ._rowver import validate as _validate

__all__ = ["__version__", "Error", "File", "open", "validate", "set_tool", "drop_tool"]

# NumPy dtype for each .rvr scalar kind (values are stored little-endian).
_KINDS = {
    "b1": _np.dtype("?"), "i1": _np.dtype("i1"), "i2": _np.dtype("<i2"), "i4": _np.dtype("<i4"),
    "i8": _np.dtype("<i8"), "u1": _np.dtype("u1"), "u2": _np.dtype("<u2"), "u4": _np.dtype("<u4"),
    "u8": _np.dtype("<u8"), "f4": _np.dtype("<f4"), "f8": _np.dtype("<f8"),
}

# Built-in per-row columns present in every .rvr file: sample index and source tree entry number.
_ROW = ("sample", "entry")


def _typed(raw, kind):
    """View raw little-endian bytes from Rust as a read-only NumPy array of `kind`,
    copying only when the buffer is not properly aligned (e.g., an empty buffer)."""
    values = raw.view(_KINDS[kind])
    if not values.flags.aligned:
        values = values.copy()
    values.flags.writeable = False
    return values


def _read(kind, raw, offsets):
    """Convert raw column arrays returned by Rust into read-only `(values, offsets)`."""
    if offsets is not None:
        offsets.flags.writeable = False
    return _typed(raw, kind), offsets


def _owner(values):
    """Return the underlying buffer-owning array that slices of `values` keep alive."""
    base = values.base
    return base if isinstance(base, _np.ndarray) and base.nbytes == values.nbytes else values


def _before(rows, row):
    """Count elements in ascending range `rows` that are strictly less than `row`."""
    # Equivalent to clamp(ceil((row - rows.start) / rows.step), 0, len(rows)).
    return min(len(rows), max(0, -((rows.start - row) // rows.step)))


def _names(names, every):
    """Normalize a column selector: `None` -> all of `every`, a string -> `[name]`, or an iterable of strings."""
    if names is None:
        return list(every)
    if isinstance(names, str):
        return [names]
    if isinstance(names, (bytes, bytearray)) or not hasattr(names, "__iter__"):
        raise TypeError(f"{names!r} names no column: give a column's name, or a list of them")
    names = list(names)
    for name in names:
        if not isinstance(name, str):
            raise TypeError(f"{name!r} is not a column's name: name each column by its text")
    return names


def _listed(values, offsets):
    """Format a column for `f[name]`: return `values` directly, or wrap jagged columns as an Awkward array."""
    if offsets is None:
        return values
    ak = _needs("awkward", "a list column")
    return ak.Array(ak.contents.ListOffsetArray(ak.index.Index64(offsets), ak.contents.NumpyArray(values)))


def _records(values, offsets):
    """Format a column as a field in an Awkward record array, converting object-dtype text columns to Awkward strings."""
    if offsets is None and values.dtype == object:
        import awkward as ak

        return ak.Array(values.tolist())
    return _listed(values, offsets)


def _kind(record):
    """Return a column's type string matching `rvr dump` (e.g., `f4` or `jagged f4`)."""
    return f"jagged {record['content']['kind']}" if record["kind"] == "jagged" else record["kind"]


def _arrow(values, offsets):
    """Convert a column to a pyarrow array (or LargeListArray with 64-bit offsets for jagged columns)."""
    import pyarrow as pa

    return pa.array(values) if offsets is None else pa.LargeListArray.from_arrays(offsets, values)


def _needs(module, what):
    """Import an optional dependency, raising ImportError with install instructions if unavailable."""
    try:
        return __import__(module)
    except ImportError:
        raise ImportError(f"{what} needs {module}: pip install {module}") from None


def _whole(text):
    """Parse a JSON integer as `int`, falling back to `Decimal` if it exceeds Python's int digit limit."""
    try:
        return int(text)
    except ValueError:
        return _decimal.Decimal(text)


def _real(text):
    """Parse a JSON floating-point literal as `float`, falling back to `Decimal` on overflow or underflow to zero."""
    value = float(text)
    digits = text.lower().split("e")[0]
    not_zero = digits.strip("-0.") != ""
    if _math.isinf(value) or (value == 0 and not_zero):
        return _decimal.Decimal(text)
    return value


def _once(pairs):
    """Build a dict from JSON object key-value pairs, raising ValueError if any key is duplicated."""
    held = dict(pairs)
    if len(held) != len(pairs):
        raise ValueError("a member is held twice")
    return held


class _HandedOut:
    """Weak-reference cache entry for a column returned by `File.read`.
    Stays alive as long as the caller holds either the array or any slice of it."""

    def __init__(self, values, offsets):
        self.values = _weakref.ref(values)
        self.owner = _weakref.ref(_owner(values))
        self.dtype = values.dtype
        self.offsets = None if offsets is None else _weakref.ref(offsets)

    def arrays(self):
        """Return the cached `(values, offsets)`, or `None` if the underlying buffers have been collected."""
        owner = self.owner()
        offsets = None if self.offsets is None else self.offsets()
        offsets_gone = self.offsets is not None and offsets is None
        if owner is None or offsets_gone:
            return None
        values = self.values()
        if values is None:
            # Only a slice of the column is still referenced: recreate a read-only full view over the same bytes.
            values = owner.view(self.dtype)
            values.flags.writeable = False
            self.values = _weakref.ref(values)
        return values, offsets


class _Block(dict):
    """One row block yielded by `File.blocks`: maps column names to arrays, with `.rows` holding the file row slice."""


class File:
    """An open `.rvr` file. The header is validated on open; columns (stored and derived) are loaded
    on demand and weakly cached while callers retain references to them. Pickles by absolute path."""

    def __init__(self, path):
        self.path = str(path)
        self._file = _File(self.path)
        # Tool keys may contain arbitrary-precision JSON integers or floats outside float64 range.
        self.header = _json.loads(self._file.header_text, parse_int=_whole, parse_float=_real)
        # Snapshot header-derived properties so they remain accessible after close().
        self._empty = self._file.empty
        self._holes = self._file.holes()
        self._tools = self._file.tools()
        self._derived = self.header.get("derived", {}).get("columns", [])
        # Precompute readable column keys and per-sample row slices.
        self._keys = dict.fromkeys((*_ROW, *self.columns, *self.derived))
        self._per_sample = {c["name"]: c for c in self.header["data"].get("sample_cols", []) if c["name"] not in self._keys}
        self._keys.update(dict.fromkeys(self._per_sample))
        self._slices = {}
        start = 0
        for sample in self.header["data"]["samples"]:
            self._slices[sample["name"]] = slice(start, start + sample["rows"])
            start += sample["rows"]
        # Weakly cached columns returned by read(): name -> _HandedOut.
        self._held = {}
        # Jagged columns sharing one on-disk offsets array (docs/FORMAT.md §4) also share one NumPy offsets array here.
        self._shared = {
            c["name"]: (c["offsets"]["at"], c["offsets"]["size"])
            for c in self.header["data"]["cols"]
            if c["kind"] == "jagged" and c["offsets"]["size"]
        }
        self._offsets = _weakref.WeakValueDictionary()

    def __reduce__(self):
        return (File, (_os.path.abspath(self.path),))

    def _ipython_key_completions_(self):
        return self.keys()

    def __enter__(self):
        return self

    def __exit__(self, *raised):
        self.close()

    def close(self):
        """Close the underlying file handle; previously returned arrays and the header remain usable."""
        self._file = None
        self._held = {}

    def _open(self):
        """Return the underlying Rust file handle, or raise `Error` if the file has been closed."""
        file = self._file  # snapshot once in case another thread calls close()
        if file is None:
            raise Error(f"{self.path} is closed: open it again with rowver.open to read its columns")
        return file

    @property
    def rows(self):
        """Number of rows (kept events) stored in the file."""
        return self.header["data"]["rows"]

    @property
    def samples(self):
        """Sample names in row order."""
        return [s["name"] for s in self.header["data"]["samples"]]

    @property
    def columns(self):
        """Stored per-row column names in file order."""
        return [c["name"] for c in self.header["data"]["cols"]]

    @property
    def derived(self):
        """Derived column names, evaluated lazily on first access and cached like stored columns."""
        return [c["name"] for c in self._derived]

    @property
    def sample_columns(self):
        """Per-sample metadata columns as `{name: values}` (one value per sample)."""
        return {c["name"]: c["values"] for c in self.header["data"].get("sample_cols", [])}

    @property
    def labels(self):
        """Display labels for each sample, aligned with `samples`."""
        return [s["label"] for s in self.header["data"]["samples"]]

    @property
    def recipe(self):
        """Text of the `recipe.toml` recorded in the file header."""
        return self.header["made"]["recipe"]["text"]

    @property
    def study(self):
        """Recorded study source texts as `{"recipe.toml": ..., "samples.toml": ..., "samples.lock": ...}`."""
        made = self.header["made"]
        return {
            "recipe.toml": made["recipe"]["text"],
            "samples.toml": made["samples"]["text"],
            "samples.lock": made["lock"]["text"],
        }

    @property
    def signed_by(self):
        """Hex public key that signed the file (verified on open), or `None` if unsigned."""
        return self.header.get("signature", {}).get("key")

    @property
    def holes(self):
        """Unread entry ranges recorded during pressing as dicts `{sample, file, entries, kind, why}`,
        where `entries` is a half-open `(first, last)` tuple."""
        return [
            {"sample": sample, "file": file, "entries": (first, last), "kind": kind, "why": why}
            for sample, file, first, last, kind, why in self._holes
        ]

    @property
    def tools(self):
        """Custom top-level tool keys from the header (docs/FORMAT.md §11) as `{key: object}`."""
        return {key: self.header[key] for key in self._tools}

    @property
    def complete(self):
        """True if the file contains all selected entries (no holes and not emptied)."""
        return not self.holes and not self.empty

    @property
    def empty(self):
        """True if column data was stripped by `rvr empty` (restorable with `rvr refill`).
        Header metadata remains readable; reading column data raises `Error`."""
        return self._empty

    def rows_of(self, sample):
        """Return the contiguous row slice belonging to `sample`."""
        if not isinstance(sample, str) or sample not in self._slices:
            raise KeyError(f"{sample}: not a sample of {self.path}; it has {', '.join(self.samples)}")
        return self._slices[sample]

    def keys(self):
        """All column names readable via `f[name]`: `sample`, `entry`, stored columns, derived columns,
        and per-sample columns broadcast to rows."""
        return list(self._keys)

    @property
    def kinds(self):
        """Type string for each readable name, matching `rvr dump` (e.g., `f4`, `jagged f4`, `text`)."""
        kinds = {"sample": "i4", "entry": "i8"}
        kinds.update((c["name"], _kind(c)) for c in [*self.header["data"]["cols"], *self._derived])
        kinds.update((name, c["kind"]) for name, c in self._per_sample.items())
        return kinds

    def show(self):
        """Print every readable name along with its kind and origin."""
        what = {"sample": "each row's index into samples", "entry": "each row's entry in its file's tree"}
        what.update((c["name"], f"= {c['expression']}") for c in self._derived)
        what.update(dict.fromkeys(self._per_sample, "one value per sample"))
        kinds = self.kinds
        wide = max(map(len, kinds))
        print(repr(self))
        for name, kind in kinds.items():
            print(f"{name:{wide}}  {kind:10}  {what.get(name, '')}".rstrip())

    def _unknown(self, names):
        """Build a `KeyError` for unknown column names, suggesting close matches or listing valid keys."""
        near = [m for n in names for m in _difflib.get_close_matches(str(n), list(self._keys), 3)]
        has = f"did you mean {' or '.join(dict.fromkeys(near))}? f.keys() lists every one" if near else f"it has {', '.join(self._keys)}"
        return KeyError(f"{', '.join(map(str, names))}: not a column of {self.path}; {has}")

    def _per_row(self, name, codes):
        """Broadcast a per-sample column to rows using sample index array `codes`.
        Uses `object` for text, `int64`/`bool` for complete `i8`/`b1` columns, and `float64` (with NaN for missing values) otherwise."""
        column = self._per_sample[name]
        values = column["values"]
        if column["kind"] == "text":
            table = _np.array(values, dtype=object)
        elif column["kind"] in ("i8", "b1") and None not in values:
            table = _np.array(values, dtype=_np.int64 if column["kind"] == "i8" else _np.bool_)
        else:
            table = _np.array([_np.nan if v is None else float(v) for v in values], dtype=_np.float64)
        rows = table[codes]
        rows.flags.writeable = False
        return rows

    def _known(self, names):
        """Validate requested column names (defaulting to all stored and derived columns) or raise `KeyError`."""
        names = _names(names, self.columns + self.derived)
        unknown = [n for n in names if n not in self._keys]
        if unknown:
            raise self._unknown(unknown)
        return names

    def _parts(self, names, start, stop):
        """Read rows `[start, stop)` of `names` from only the overlapping chunks; returns `{name: (values, offsets)}`."""
        file = self._open()
        asked = list(dict.fromkeys(names))
        # Pass per-sample names through too so Rust validates row bounds and names them in any range error.
        got = {n: _read(*column) for n, column in zip(asked, file.rows(asked, start, stop)) if column is not None}
        if any(n in self._per_sample for n in asked):
            codes = got["sample"][0] if "sample" in got else _read(*file.rows(["sample"], start, stop)[0])[0]
            got.update((n, (self._per_row(n, codes), None)) for n in asked if n in self._per_sample)
        return {n: got[n] for n in names}

    def _part(self, name, start, stop):
        """Read rows `[start, stop)` of a single column as `(values, offsets)`."""
        return self._parts([name], start, stop)[name]

    # Disallow iteration: len(f) is the row count, so list(f) would preallocate by row count instead of keys.
    __iter__ = __reversed__ = None

    def __len__(self):
        return self.rows

    def __contains__(self, name):
        return isinstance(name, str) and name in self._keys

    def __repr__(self):
        derived = f", {len(self.derived)} derived" if self.derived else ""
        empty = ", empty" if self.empty else ""
        closed = ", closed" if self._file is None else ""
        return f"<rowver.File {self.path!r}: {self.rows} rows, {len(self.columns)} columns{derived}, {len(self.samples)} samples{empty}{closed}>"

    def __getitem__(self, name):
        """Read a column by name as a NumPy array (or an Awkward array for jagged columns).
        `sample` gives each row's index into `samples`, and `entry` gives its source tree entry number."""
        if not isinstance(name, str):
            raise TypeError(f"f[...] takes one column's name, not {name!r}: f.read, f.arrays and f.to_pandas take a list of names, and f[name][a:b] or f.slice(name, a, b) gives rows a to b")
        return _listed(*self.read([name])[name])

    def read(self, names=None, sample=None):
        """Read columns by name (defaulting to all stored and derived columns) in parallel as
        `{name: (values, offsets)}`, where `offsets` is `None` for flat columns and defines
        `values[offsets[r]:offsets[r + 1]]` for jagged rows. If `sample` is given, only that
        sample's chunks are read. Returned arrays are read-only."""
        names = self._known(names)
        if sample is not None:
            rows = self.rows_of(sample)
            return self._parts(names, rows.start, rows.stop)
        # Snapshot the cache dict so a concurrent close() or forget() does not cause KeyError.
        held = self._held
        got = {}
        for name in dict.fromkeys(names):
            handed_out = held.get(name)
            got[name] = None if handed_out is None else handed_out.arrays()
        missing = [n for n, arrays in got.items() if arrays is None]
        if missing:
            file = self._open()
            wanted = [n for n in missing if n not in self._per_sample]
            for name, column in zip(wanted, file.columns(wanted) if wanted else []):
                values, offsets = _read(*column)
                if offsets is not None and name in self._shared:
                    offsets = self._offsets.setdefault(self._shared[name], offsets)
                got[name] = (values, offsets)
            for name in missing:
                if name in self._per_sample:
                    codes = got["sample"][0] if got.get("sample") else self.read(["sample"])["sample"][0]
                    got[name] = (self._per_row(name, codes), None)
                held[name] = _HandedOut(*got[name])
        return {n: got[n] for n in names}

    def slice(self, name, start=None, stop=None):
        """Read rows `[start, stop)` of a column, returning the same array type as `f[name]`.
        Only overlapping chunks are decoded and checksummed; derived columns are verified once
        per open file. Supports omitted bounds, negative indices, and stepped `slice` objects."""
        if not isinstance(name, str):
            raise TypeError(f"{name!r} is not a column's name: name each column by its text")
        if name not in self:
            raise self._unknown([name])
        if isinstance(start, slice):
            if stop is not None:
                raise TypeError("f.slice takes a slice, or a first and a last row, not both")
            return self._ranged(name, range(*start.indices(self.rows)))
        start = 0 if start is None else start
        stop = self.rows if stop is None else stop
        try:
            asked = _operator.index(start), _operator.index(stop)
        except TypeError:
            raise TypeError(f"rows {start!r} to {stop!r} of {name} are asked for: give whole numbers, or leave one out") from None
        if min(asked) < -self.rows:
            raise Error(f"rows {asked[0]} to {asked[1]} of {name} are asked for, and the file has {self.rows}: a negative row counts from its end, back to -{self.rows}")
        first, last = (at + self.rows if at < 0 else at for at in asked)
        return _listed(*self._part(name, first, last))

    def _ranged(self, name, rows):
        """Read the row indices in `rows` (a valid range within `[0, self.rows)`)."""
        if len(rows) == 0:
            return _listed(*self._part(name, 0, 0))
        if abs(rows.step) > 1:
            return self._stepped(name, rows)
        first = min(rows[0], rows[-1])
        last = max(rows[0], rows[-1])
        return _listed(*self._part(name, first, last + 1))[::rows.step]

    def _stepped(self, name, rows, most=1 << 20):
        """Read a stepped range (`abs(step) > 1`) in bounded chunk runs (at most `most` chunk rows
        at once), copying only the selected rows so intermediate chunks are not retained."""
        up = rows if rows.step > 0 else rows[::-1]
        # Group adjacent touched chunks into bounded runs, storing [first, last) indices into `up`.
        runs = []
        start = None
        for a, b in self._open().chunks():
            first = _before(up, a)
            last = _before(up, b)
            if first == last:
                start = None
            elif start is not None and b - start <= most:
                runs[-1][1] = last
            else:
                runs.append([first, last])
                start = a
        given = None
        lists = []
        for first, last in runs:
            asked = up[first:last]
            values, offsets = self._part(name, asked[0], asked[-1] + 1)
            if offsets is not None:
                ak = _needs("awkward", "a list column")
                lists.append(ak.to_packed(_listed(values, offsets)[::up.step]))
                continue
            if given is None:
                given = _np.empty(len(up), values.dtype)
            given[first:last] = values[::up.step]
        if lists:
            given = lists[0] if len(lists) == 1 else ak.concatenate(lists)
        else:
            given.flags.writeable = False
        return given if rows.step > 0 else given[::-1]

    def blocks(self, names=None, rows=1 << 20, sample=None):
        """Iterate over the file in chunk-aligned row blocks of at most `rows` rows (at least one
        chunk). Each block is a dict mapping column names to arrays, with `block.rows` giving its
        file row slice. Defaults to all stored and derived columns, or restricts to `sample`."""
        names = self._known(names)
        kinds = self.kinds
        if any(kinds[n].startswith("jagged") for n in names):
            _needs("awkward", "a list column")
        try:
            most = _operator.index(rows)
        except TypeError:
            raise TypeError(f"blocks of {rows!r} rows are asked for: give a whole number of rows") from None
        if most < 1:
            raise ValueError(f"blocks of {most} rows are asked for: give 1 or more")
        within = slice(0, self.rows) if sample is None else self.rows_of(sample)
        chunks = [c for c in self._open().chunks() if within.start <= c[0] and c[1] <= within.stop]
        return self._blocks(names, most, chunks)

    def _blocks(self, names, most, chunks):
        """Yield chunk-aligned blocks of at most `most` rows covering `chunks`."""
        at = 0
        while at < len(chunks):
            start = chunks[at][0]
            to = at + 1
            while to < len(chunks) and chunks[to][1] - start <= most:
                to += 1
            at = to
            rows = slice(start, chunks[to - 1][1])
            block = _Block((n, _listed(*part)) for n, part in self._parts(names, rows.start, rows.stop).items())
            block.rows = rows
            yield block
            # Drop reference before loading the next block so the caller can release memory.
            del block

    def forget(self, *names):
        """Evict cached column entries (named columns, or all columns if none given) so the next
        read reloads them from disk."""
        for name in names or list(self._held):
            self._held.pop(name, None)

    def _table(self, columns, sample):
        """Load `sample` indices, `entry` numbers, and requested columns for `arrays`, `to_arrow`, and `to_pandas`."""
        names = [n for n in _names(columns, self.columns + self.derived) if n not in _ROW]
        read = self.read([*_ROW, *names], sample)
        return read.pop("sample")[0], read.pop("entry")[0], read

    def arrays(self, columns=None, sample=None):
        """Return columns (all stored and derived by default) as an Awkward record array with
        categorical `sample` names and `entry` first. Optionally restrict to one `sample`."""
        ak = _needs("awkward", "arrays()")
        codes, entry, read = self._table(columns, sample)
        named = ak.contents.IndexedArray(ak.index.Index64(codes.astype(_np.int64)), ak.to_layout(self.samples),
                                         parameters={"__array__": "categorical"})
        fields = {"sample": ak.Array(named), "entry": entry}
        fields.update((name, _records(*column)) for name, column in read.items())
        return ak.zip(fields, depth_limit=1)

    def to_arrow(self, columns=None, sample=None):
        """Return columns (all stored and derived by default) as a `pyarrow.Table` with dictionary-encoded
        `sample` names and `entry` first (jagged columns use `LargeListArray`). Optionally restrict to `sample`."""
        pa = _needs("pyarrow", "to_arrow()")
        codes, entry, read = self._table(columns, sample)
        table = {"sample": pa.DictionaryArray.from_arrays(codes, pa.array(self.samples)), "entry": entry}
        table.update((name, _arrow(*column)) for name, column in read.items())
        return pa.table(table)

    def to_pandas(self, columns=None, sample=None):
        """Return columns (all stored and derived by default) as a pandas DataFrame with categorical
        `sample` and `entry` first. Jagged columns require pyarrow and use Arrow extension arrays."""
        pd = _needs("pandas", "to_pandas()")
        codes, entry, read = self._table(columns, sample)
        frame = {"sample": pd.Categorical.from_codes(codes, self.samples), "entry": entry}
        for name, (values, offsets) in read.items():
            if offsets is None:
                frame[name] = values
            else:
                _needs("pyarrow", "to_pandas() of a list column")
                frame[name] = pd.arrays.ArrowExtensionArray(_arrow(values, offsets))
        return pd.DataFrame(frame)

    def to_parquet(self, path, columns=None, sample=None):
        """Write columns (all stored and derived by default) to a Parquet file via `to_arrow`."""
        _needs("pyarrow", "to_parquet()")
        import pyarrow.parquet as pq

        pq.write_table(self.to_arrow(columns, sample), str(path))


def open(path):
    """Open a `.rvr` file and return a `File` reader."""
    return File(path)


def _dumps(value):
    """Serialize `value` to JSON, writing finite `Decimal` instances as raw numeric tokens."""
    # json.dumps does not serialize Decimal natively: substitute unique placeholder strings and replace them afterward.
    decimals = []
    mark = f"rowver-decimal-{_uuid.uuid4()}-"

    def marked(o):
        if not isinstance(o, _decimal.Decimal):
            raise TypeError(f"Object of type {type(o).__name__} is not JSON serializable")
        if not o.is_finite():
            raise ValueError(f"Out of range Decimal values are not JSON compliant: {o}")
        decimals.append(str(o))
        return f"{mark}{len(decimals) - 1}"

    text = _json.dumps(value, allow_nan=False, default=marked)
    for at, digits in enumerate(decimals):
        text = text.replace(f'"{mark}{at}"', digits, 1)
    return text


def set_tool(path, key, value):
    """Set top-level tool key `key` on the `.rvr` file at `path` to JSON object `value` (NaN/Inf raise ValueError)."""
    _set_tool(str(path), key, _dumps(value).encode())


def drop_tool(path, key, *keys):
    """Remove one or more top-level tool keys from `path` in a single atomic update, returning the removed value(s)."""
    dropped = []
    for copies in _drop_tool(str(path), [key, *keys]):
        loaded = tuple(map(_loaded, copies))
        # Return a tuple when the header contained duplicate copies of the same key (distinguishable from json.loads output).
        dropped.append(loaded[0] if len(loaded) == 1 else loaded)
    return tuple(dropped) if keys else dropped[0]


def _loaded(data):
    """Decode a removed tool key payload to a Python object, falling back to a UTF-8 string on
    JSON parse failure or raw `bytes` if the payload is not valid UTF-8."""
    try:
        text = data.decode()
    except UnicodeDecodeError:
        return data
    try:
        return _json.loads(text, parse_int=_whole, parse_float=_real, object_pairs_hook=_once)
    except Exception:
        return text


def validate(path):
    """Fully validate `path` (equivalent to `rvr validate`), returning `(rows, columns)` or raising `Error`.
    Emptied files validate by header alone; check `File.empty` to distinguish them."""
    return _validate(str(path))
