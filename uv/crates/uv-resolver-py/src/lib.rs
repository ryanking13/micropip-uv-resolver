//! The Python extension module `micropip_uv_resolver._uv`: uv's resolver, with
//! fetches done by a Python callable.
//!
//! In Pyodide, the callable can block on an async fetch with
//! `pyodide.ffi.run_sync` (JSPI suspends the whole stack, including this
//! module), so other asyncio tasks keep running while uv waits. Natively, any
//! blocking fetch works.

use std::sync::Arc;

use pyo3::prelude::*;
use pyo3::types::PyBytes;
use uv_resolver_core::{Fetch, resolve_json};

/// A Python callable `fetch(url: str, accept: str) -> tuple[int, bytes]`.
struct PyFetch(Py<PyAny>);

impl Fetch for PyFetch {
    fn fetch(&self, url: &str, accept: &str) -> Result<(u16, Vec<u8>), String> {
        Python::attach(|py| {
            let result = self
                .0
                .call1(py, (url, accept))
                .map_err(|error| error.to_string())?;
            let (status, body) = result
                .bind(py)
                .extract::<(u16, Bound<'_, PyBytes>)>()
                .map_err(|error| error.to_string())?;
            Ok((status, body.as_bytes().to_vec()))
        })
    }
}

/// Resolve the JSON `request`, calling `fetch(url, accept)` for index pages and
/// wheel metadata. Returns the result as JSON (`{"ok": ..., ...}`); a panic in
/// uv is raised as `pyo3_runtime.PanicException`.
#[pyfunction]
fn resolve(py: Python<'_>, request: &str, fetch: Py<PyAny>) -> String {
    let request = request.to_owned();
    // Release the GIL while uv works; fetches take it back.
    py.detach(move || resolve_json(&request, Arc::new(PyFetch(fetch))))
}

/// Panic, for tests: a panic must reach Python as an exception, not abort the runtime.
#[pyfunction]
fn _panic_for_tests() {
    panic!("a test panic");
}

#[pymodule]
fn _uv(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(resolve, m)?)?;
    m.add_function(wrap_pyfunction!(_panic_for_tests, m)?)?;
    Ok(())
}
