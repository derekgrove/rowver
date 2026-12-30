//! PyO3 native extension for the `rowver` Python package: opens `.rvr` files, transfers
//! decoded column bytes to NumPy (converting jagged offsets to `i64`), and embeds the `rvr` CLI.
//! `python/rowver` builds the public Python API on top of this module.

use numpy::{IntoPyArray, PyArray1};
use pyo3::exceptions::PyException;
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use rowver::change::Locked;
use rowver::rvr::{Held, Reader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pyo3::create_exception!(
    rowver,
    Error,
    PyException,
    "A .rvr file that cannot be read, or a problem found in one."
);

fn failed(error: impl std::fmt::Display) -> PyErr {
    Error::new_err(error.to_string())
}

/// Format an error against `path` in plain language as a Python `rowver.Error`.
fn failed_at(path: &Path, error: &rowver::Error) -> PyErr {
    failed(rowver::plain(path, error))
}

/// NumPy `i64` offset array for a jagged column.
type Offsets<'py> = Bound<'py, PyArray1<i64>>;

/// Raw column tuple returned to Python: `(kind, little_endian_bytes, optional_offsets)`.
type Column<'py> = (String, Bound<'py, PyArray1<u8>>, Option<Offsets<'py>>);

/// Convert read columns to NumPy arrays, deduplicating shared jagged offset buffers
/// (`docs/FORMAT.md` §7) so columns backed by the same `Arc` share one NumPy array.
fn handed(py: Python<'_>, read: Vec<Option<Held>>) -> Vec<Option<Column<'_>>> {
    let mut shared: Vec<(Arc<Vec<usize>>, Offsets<'_>)> = Vec::new();
    let mut offsets_array = |offsets: Arc<Vec<usize>>| {
        let known = shared.iter().find(|(held, _)| Arc::ptr_eq(held, &offsets));
        if let Some((_, array)) = known {
            return array.clone();
        }
        let as_i64: Vec<i64> = offsets.iter().map(|offset| *offset as i64).collect();
        let array = as_i64.into_pyarray(py);
        shared.push((offsets, array.clone()));
        array
    };
    let mut one = |held: Held| {
        let offsets = held.offsets.map(&mut offsets_array);
        (held.kind, held.bytes.into_pyarray(py), offsets)
    };
    read.into_iter().map(|held| held.map(&mut one)).collect()
}

/// Extract a Python integer row index into `i64`, clamping out-of-range values to `i64::MIN` / `i64::MAX`.
fn row(at: &Bound<'_, PyAny>) -> PyResult<i64> {
    match at.extract::<i64>() {
        Err(e) if e.is_instance_of::<pyo3::exceptions::PyOverflowError>(at.py()) => {
            Ok(if at.lt(0)? { i64::MIN } else { i64::MAX })
        }
        held => held,
    }
}

/// An open `.rvr` file whose header has been validated and whose arrays are loaded on demand.
#[pyclass(frozen, module = "rowver._rowver")]
struct File {
    reader: Reader,
}

impl File {
    /// Format a read error with this file's path as a Python `rowver.Error`.
    fn located(&self, error: &rowver::Error) -> PyErr {
        failed_at(self.reader.path(), error)
    }
}

#[pymethods]
impl File {
    /// Open `path` and validate its header.
    #[new]
    fn new(py: Python<'_>, path: PathBuf) -> PyResult<Self> {
        match py.detach(|| Reader::open(&path)) {
            Ok(reader) => Ok(File {
                reader: reader.trusting(),
            }),
            Err(rowver::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Err(
                pyo3::exceptions::PyFileNotFoundError::new_err(rowver::plain_io(&path, &e)),
            ),
            Err(e) => Err(failed_at(&path, &e)),
        }
    }

    /// Raw UTF-8 JSON header bytes as stored in the file.
    #[getter]
    fn header_text<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let text = self.reader.header_text().map_err(|e| self.located(&e))?;
        Ok(PyBytes::new(py, &text))
    }

    /// Top-level tool key names (`docs/FORMAT.md` §11) in header order.
    fn tools(&self) -> Vec<String> {
        rowver::rvr::tool_names(self.reader.header())
            .map(str::to_owned)
            .collect()
    }

    /// Unread entry ranges from the header as `(sample, file, first, last, kind, why)`.
    fn holes(&self) -> Vec<(String, String, u64, u64, String, String)> {
        rowver::rvr::holes(self.reader.header())
            .into_iter()
            .map(|h| (h.sample, h.file, h.first, h.last, h.kind, h.why))
            .collect()
    }

    /// True if column data was stripped by `rvr empty`.
    #[getter]
    fn empty(&self) -> bool {
        self.reader.empty()
    }

    /// Decode rows `start..stop` for the requested columns (or `sample`/`entry`) using a thread pool;
    /// returns `None` entries for names not present in the file.
    fn rows<'py>(
        &self,
        py: Python<'py>,
        names: Vec<String>,
        start: &Bound<'py, PyAny>,
        stop: &Bound<'py, PyAny>,
    ) -> PyResult<Vec<Option<Column<'py>>>> {
        let (start, stop) = self
            .reader
            .asked(&names.join(", "), row(start)?, row(stop)?)
            .map_err(|e| self.located(&e))?;
        let read = py.detach(|| self.reader.slices(&names, start, stop));
        Ok(handed(py, read.map_err(|e| self.located(&e))?))
    }

    /// Row index bounds `(first, end)` for each chunk in file order (`docs/FORMAT.md` §7).
    fn chunks(&self) -> PyResult<Vec<(usize, usize)>> {
        self.reader.chunk_spans().map_err(|e| self.located(&e))
    }

    /// Decode all rows of the named columns (or `sample`/`entry`) in a thread pool and evaluate
    /// requested derived columns; returns `None` entries for missing names.
    fn columns<'py>(
        &self,
        py: Python<'py>,
        names: Vec<String>,
    ) -> PyResult<Vec<Option<Column<'py>>>> {
        let read = py.detach(|| self.reader.columns(&names));
        Ok(handed(py, read.map_err(|e| self.located(&e))?))
    }
}

/// Fully validate `path` (as `rvr validate` does), returning `(rows, columns)` or raising `Error`.
#[pyfunction]
fn validate(py: Python<'_>, path: PathBuf) -> PyResult<(usize, usize)> {
    let checked = py.detach(|| rowver::rvr::validate_file(&path));
    let summary = checked.map_err(|e| failed_at(&path, &e))?;
    Ok((summary.rows, summary.columns))
}

/// Set top-level tool key `key` on `path` to the JSON object in `text` (`docs/SPEC.md` §11.9).
#[pyfunction]
fn set_tool(py: Python<'_>, path: PathBuf, key: String, text: Vec<u8>) -> PyResult<()> {
    // Report invalid key names against the file path, and invalid JSON payloads against the given value.
    let value =
        rowver::change::tool_data(&key, &text).map_err(|e| match rowver::rvr::tool_key(&key) {
            Ok(()) => failed(format!("the value given for {e}")),
            Err(_) => failed_at(&path, &e),
        })?;
    let set = || rowver::change::set_tool(&Locked::take(&path)?, &key, value);
    py.detach(set).map_err(|e| failed_at(&path, &e))
}

/// Drop `keys` from `path` in one atomic update, returning the raw JSON bytes of every removed copy.
#[pyfunction]
fn drop_tool<'py>(
    py: Python<'py>,
    path: PathBuf,
    keys: Vec<String>,
) -> PyResult<Vec<Vec<Bound<'py, PyBytes>>>> {
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let drop = || rowver::change::drop_tool(&Locked::take(&path)?, &keys);
    let dropped = py.detach(drop).map_err(|e| failed_at(&path, &e))?;
    let objects = |copies: &Vec<Vec<u8>>| copies.iter().map(|b| PyBytes::new(py, b)).collect();
    Ok(dropped.iter().map(objects).collect())
}

/// A CLI argument passed from Python, either a UTF-8 string or raw OS bytes (`os.fsencode`).
#[derive(FromPyObject)]
enum Arg {
    Bytes(Vec<u8>),
    Text(String),
}

/// Run the embedded `rvr` CLI with `args` and return its exit code.
#[pyfunction(name = "rvr")]
fn run_rvr(py: Python<'_>, args: Vec<Arg>) -> u8 {
    let args: Vec<std::ffi::OsString> = args
        .into_iter()
        .map(|arg| match arg {
            Arg::Text(text) => text.into(),
            #[cfg(unix)]
            Arg::Bytes(bytes) => std::os::unix::ffi::OsStringExt::from_vec(bytes),
            #[cfg(not(unix))]
            Arg::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned().into(),
        })
        .collect();
    py.detach(|| {
        let code = ::rvr::run(&args);
        // Explicitly flush Rust stdout because Python will not flush Rust's buffered stdout on exit.
        let _ = std::io::Write::flush(&mut std::io::stdout());
        code
    })
}

/// Configure broken stdout pipes to exit quietly with status 141, matching the standalone `rvr` binary.
#[pyfunction]
fn quiet_on_closed_pipe() {
    ::rvr::quiet_on_closed_pipe();
}

#[pymodule]
fn _rowver(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add("__version__", env!("CARGO_PKG_VERSION"))?;
    module.add_class::<File>()?;
    module.add("Error", module.py().get_type::<Error>())?;
    module.add_function(wrap_pyfunction!(validate, module)?)?;
    module.add_function(wrap_pyfunction!(set_tool, module)?)?;
    module.add_function(wrap_pyfunction!(drop_tool, module)?)?;
    module.add_function(wrap_pyfunction!(run_rvr, module)?)?;
    module.add_function(wrap_pyfunction!(quiet_on_closed_pipe, module)?)?;
    Ok(())
}
