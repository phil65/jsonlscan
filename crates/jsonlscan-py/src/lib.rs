//! Python bindings: the native half of the `jsonlscan` package.
//!
//! The Python side builds the JSON spec (from builders or plain dicts) and wraps the results;
//! this module converts between Python objects and the spec / values, and runs the scan with
//! the interpreter detached, so other Python threads keep running (and, on a free-threaded
//! build, nothing is serialized at all).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use jsonlscan::{AggregateQuery, Options, SelectQuery, Stats, Table, Value};
use pyo3::exceptions::{PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};

/// How deep dicts and lists can be nested in a spec: everything that reads it is recursive, and
/// overflowing the stack ends the process.
const MAX_SPEC_DEPTH: usize = 500;

/// Convert a spec built from plain Python data (dicts, lists, str, int, float, bool, None) with
/// at most `depth` levels of dicts and lists.
fn to_json(obj: &Bound<'_, PyAny>, depth: usize) -> PyResult<serde_json::Value> {
    if obj.is_none() {
        return Ok(serde_json::Value::Null);
    }
    // bool before int: bool is a subclass of int.
    if let Ok(b) = obj.cast::<PyBool>() {
        return Ok(serde_json::Value::Bool(b.is_true()));
    }
    if obj.is_instance_of::<PyInt>() {
        if let Ok(i) = obj.extract::<i64>() {
            return Ok(serde_json::Value::from(i));
        }
        if let Ok(u) = obj.extract::<u64>() {
            return Ok(serde_json::Value::from(u));
        }
        return Err(PyValueError::new_err(format!(
            "integer out of range: {obj}"
        )));
    }
    if let Ok(f) = obj.cast::<PyFloat>() {
        let value = f.value();
        return serde_json::Number::from_f64(value)
            .map(serde_json::Value::Number)
            .ok_or_else(|| PyValueError::new_err(format!("{value} has no JSON representation")));
    }
    if let Ok(s) = obj.cast::<PyString>() {
        return Ok(serde_json::Value::String(s.to_str()?.to_owned()));
    }
    // Also the way out of a dict or list that contains itself.
    let below = || {
        depth.checked_sub(1).ok_or_else(|| {
            PyValueError::new_err(format!(
                "a spec can't be nested deeper than {MAX_SPEC_DEPTH} levels"
            ))
        })
    };
    if let Ok(d) = obj.cast::<PyDict>() {
        let depth = below()?;
        let mut map = serde_json::Map::with_capacity(d.len());
        for (key, value) in d.iter() {
            let key = key.cast::<PyString>().map_err(|_| {
                PyTypeError::new_err(format!("spec keys must be strings, got {key}"))
            })?;
            map.insert(key.to_str()?.to_owned(), to_json(&value, depth)?);
        }
        return Ok(serde_json::Value::Object(map));
    }
    if let Ok(list) = obj.cast::<PyList>() {
        let depth = below()?;
        return list
            .iter()
            .map(|item| to_json(&item, depth))
            .collect::<PyResult<_>>()
            .map(serde_json::Value::Array);
    }
    if let Ok(tuple) = obj.cast::<PyTuple>() {
        let depth = below()?;
        return tuple
            .iter()
            .map(|item| to_json(&item, depth))
            .collect::<PyResult<_>>()
            .map(serde_json::Value::Array);
    }
    Err(PyTypeError::new_err(format!(
        "can't use {} in a spec (expected dict, list, tuple, str, int, float, bool or None)",
        obj.get_type().name()?
    )))
}

fn json_to_py<'py>(py: Python<'py>, value: &serde_json::Value) -> PyResult<Bound<'py, PyAny>> {
    Ok(match value {
        serde_json::Value::Null => py.None().into_bound(py),
        serde_json::Value::Bool(b) => PyBool::new(py, *b).to_owned().into_any(),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.into_pyobject(py)?.into_any()
            } else if let Some(u) = n.as_u64() {
                u.into_pyobject(py)?.into_any()
            } else {
                n.as_f64().unwrap_or(f64::NAN).into_pyobject(py)?.into_any()
            }
        }
        serde_json::Value::String(s) => PyString::new(py, s).into_any(),
        serde_json::Value::Array(items) => PyList::new(
            py,
            items
                .iter()
                .map(|v| json_to_py(py, v))
                .collect::<PyResult<Vec<_>>>()?,
        )?
        .into_any(),
        serde_json::Value::Object(map) => {
            let dict = PyDict::new(py);
            for (k, v) in map {
                dict.set_item(k, json_to_py(py, v)?)?;
            }
            dict.into_any()
        }
    })
}

fn value_to_py<'py>(py: Python<'py>, value: Value) -> PyResult<Bound<'py, PyAny>> {
    Ok(match value {
        Value::Null => py.None().into_bound(py),
        Value::Bool(b) => PyBool::new(py, b).to_owned().into_any(),
        Value::Int(i) => i.into_pyobject(py)?.into_any(),
        Value::UInt(u) => u.into_pyobject(py)?.into_any(),
        Value::Float(f) => f.into_pyobject(py)?.into_any(),
        Value::String(s) => PyString::new(py, &s).into_any(),
        Value::Json(text) => {
            let parsed: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
                PyRuntimeError::new_err(format!("unexpected invalid JSON in a result: {e}"))
            })?;
            json_to_py(py, &parsed)?
        }
        Value::List(items) => PyList::new(
            py,
            items
                .into_iter()
                .map(|v| value_to_py(py, v))
                .collect::<PyResult<Vec<_>>>()?,
        )?
        .into_any(),
    })
}

fn stats_to_py<'py>(py: Python<'py>, stats: &Stats) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("files", stats.files)?;
    dict.set_item("bytes", stats.bytes)?;
    dict.set_item("lines", stats.lines)?;
    dict.set_item("skipped", stats.skipped)?;
    dict.set_item("parsed", stats.parsed)?;
    dict.set_item("invalid", stats.invalid)?;
    dict.set_item("matched", stats.matched)?;
    let errors = PyList::empty(py);
    for error in &stats.errors {
        errors.append((error.path.as_str(), error.message.as_str()))?;
    }
    dict.set_item("errors", errors)?;
    Ok(dict)
}

/// `(columns, rows, stats)`: rows as tuples.
fn table_to_py(py: Python<'_>, table: Table) -> PyResult<Py<PyAny>> {
    let columns = PyTuple::new(py, &table.columns)?;
    let stats = stats_to_py(py, &table.stats)?;
    let rows = PyList::empty(py);
    for row in table.rows {
        let cells = row
            .into_iter()
            .map(|v| value_to_py(py, v))
            .collect::<PyResult<Vec<_>>>()?;
        rows.append(PyTuple::new(py, cells)?)?;
    }
    Ok(
        PyTuple::new(py, [columns.into_any(), rows.into_any(), stats.into_any()])?
            .into_any()
            .unbind(),
    )
}

fn spec<T: serde::de::DeserializeOwned>(obj: &Bound<'_, PyAny>) -> PyResult<T> {
    let value = to_json(obj, MAX_SPEC_DEPTH)?;
    serde_json::from_value(value).map_err(|e| PyValueError::new_err(format!("invalid query: {e}")))
}

fn run_error(error: jsonlscan::Error) -> PyErr {
    match error {
        jsonlscan::Error::Spec(e) => PyValueError::new_err(e.message().to_owned()),
        other => PyRuntimeError::new_err(other.to_string()),
    }
}

#[allow(clippy::fn_params_excessive_bools)]
fn options(
    threads: Option<usize>,
    chunk_size: Option<usize>,
    prefilter: bool,
    extensions: Vec<String>,
    recursive: bool,
    mmap: bool,
) -> Options {
    Options {
        threads,
        chunk_size,
        prefilter,
        extensions,
        recursive,
        // SAFETY: `mmap=True` is the caller's opt-in; the Python docstrings state the contract
        // (no truncating or rewriting the files while they are scanned).
        mmap: if mmap {
            unsafe { jsonlscan::Mmap::on() }
        } else {
            jsonlscan::Mmap::OFF
        },
        cancel: None,
    }
}

/// How often the calling thread wakes to run `py.check_signals()` during a long query.
const SIGNAL_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Run `work` on a background thread while periodically polling Python signal handlers.
/// If a signal raises (e.g. `KeyboardInterrupt` or `signal.alarm`), sets the cancel flag and
/// waits for the worker to stop (with the interpreter detached) before returning the error.
fn run_interruptible<T: Send>(
    py: Python<'_>,
    mut options: Options,
    work: impl FnOnce(&Options) -> Result<T, jsonlscan::Error> + Send,
) -> PyResult<T> {
    let cancel = Arc::new(AtomicBool::new(false));
    options.cancel = Some(Arc::clone(&cancel));
    let done: (Mutex<Option<Result<T, jsonlscan::Error>>>, Condvar) =
        (Mutex::new(None), Condvar::new());
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            let result = work(&options);
            let (lock, cvar) = &done;
            let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            *guard = Some(result);
            cvar.notify_one();
        });
        loop {
            let finished = py.detach(|| {
                let (lock, cvar) = &done;
                let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.is_none() {
                    let (g, _) = cvar
                        .wait_timeout(guard, SIGNAL_POLL_INTERVAL)
                        .unwrap_or_else(PoisonError::into_inner);
                    guard = g;
                }
                guard.take()
            });
            if let Some(result) = finished {
                py.detach(|| {
                    let _ = handle.join();
                });
                return result.map_err(run_error);
            }
            if handle.is_finished() {
                let join_result = py.detach(|| handle.join());
                if let Err(payload) = join_result {
                    std::panic::resume_unwind(payload);
                }
                let mut guard = done.0.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(result) = guard.take() {
                    return result.map_err(run_error);
                }
                return Err(PyRuntimeError::new_err("query worker exited unexpectedly"));
            }
            if let Err(err) = py.check_signals() {
                cancel.store(true, Ordering::Relaxed);
                py.detach(|| {
                    let _ = handle.join();
                });
                return Err(err);
            }
        }
    })
}

/// Run a select query: `spec` is `{"select": {...}, "where": ...}`.
#[pyfunction]
#[pyo3(signature = (paths, spec, *, threads=None, chunk_size=None, prefilter=true, extensions=vec!["jsonl".to_owned()], recursive=true, mmap=false))]
#[allow(
    clippy::too_many_arguments,
    clippy::needless_pass_by_value,
    clippy::fn_params_excessive_bools
)]
fn scan(
    py: Python<'_>,
    paths: Vec<PathBuf>,
    spec: &Bound<'_, PyAny>,
    threads: Option<usize>,
    chunk_size: Option<usize>,
    prefilter: bool,
    extensions: Vec<String>,
    recursive: bool,
    mmap: bool,
) -> PyResult<Py<PyAny>> {
    let query: SelectQuery = self::spec(spec)?;
    let options = options(threads, chunk_size, prefilter, extensions, recursive, mmap);
    let table = run_interruptible(py, options, |opts| jsonlscan::scan(&paths, &query, opts))?;
    table_to_py(py, table)
}

/// Run an aggregate query: `spec` is `{"aggregate": {...}, "group_by": ..., "where": ...}`.
#[pyfunction]
#[pyo3(signature = (paths, spec, *, threads=None, chunk_size=None, prefilter=true, extensions=vec!["jsonl".to_owned()], recursive=true, mmap=false))]
#[allow(
    clippy::too_many_arguments,
    clippy::needless_pass_by_value,
    clippy::fn_params_excessive_bools
)]
fn aggregate(
    py: Python<'_>,
    paths: Vec<PathBuf>,
    spec: &Bound<'_, PyAny>,
    threads: Option<usize>,
    chunk_size: Option<usize>,
    prefilter: bool,
    extensions: Vec<String>,
    recursive: bool,
    mmap: bool,
) -> PyResult<Py<PyAny>> {
    let query: AggregateQuery = self::spec(spec)?;
    let options = options(threads, chunk_size, prefilter, extensions, recursive, mmap);
    let table = run_interruptible(py, options, |opts| {
        jsonlscan::aggregate(&paths, &query, opts)
    })?;
    table_to_py(py, table)
}

/// The files containing `needle`: `(files, stats)`.
#[pyfunction]
#[pyo3(signature = (paths, needle, *, threads=None, chunk_size=None, extensions=vec!["jsonl".to_owned()], recursive=true, mmap=false))]
#[allow(clippy::too_many_arguments, clippy::needless_pass_by_value)]
fn search(
    py: Python<'_>,
    paths: Vec<PathBuf>,
    needle: Vec<u8>,
    threads: Option<usize>,
    chunk_size: Option<usize>,
    extensions: Vec<String>,
    recursive: bool,
    mmap: bool,
) -> PyResult<Py<PyAny>> {
    let options = options(threads, chunk_size, true, extensions, recursive, mmap);
    let matches = run_interruptible(py, options, |opts| jsonlscan::search(&paths, &needle, opts))?;
    let files = PyList::new(py, &matches.files)?;
    let stats = stats_to_py(py, &matches.stats)?;
    Ok(PyTuple::new(py, [files.into_any(), stats.into_any()])?
        .into_any()
        .unbind())
}

#[pymodule(gil_used = false)]
fn _jsonlscan(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(scan, m)?)?;
    m.add_function(wrap_pyfunction!(aggregate, m)?)?;
    m.add_function(wrap_pyfunction!(search, m)?)?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
