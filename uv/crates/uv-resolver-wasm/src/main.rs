//! The JS module (`uv-resolver.mjs`): uv's resolver as a standalone Emscripten
//! program, fetching through a JSPI import (`fetch.js`).

#[cfg(not(target_os = "emscripten"))]
fn main() {}

#[cfg(target_os = "emscripten")]
mod emscripten {
    use std::ffi::{CStr, CString, c_char};
    use std::sync::{Arc, Once};

    use tracing_subscriber::prelude::*;
    use uv_resolver_core::{Fetch, ResolveOutput, resolve_json};

    unsafe extern "C" {
        fn uv_js_fetch(
            url: *const c_char,
            accept: *const c_char,
            out_length: *mut u32,
            out_status: *mut u32,
        ) -> *mut u8;
    }

    /// Fetches through `fetch.js` (a JSPI import: suspends the wasm stack).
    struct JsFetch;

    impl Fetch for JsFetch {
        fn fetch(&self, url: &str, accept: &str) -> Result<(u16, Vec<u8>), String> {
            let url = CString::new(url).map_err(|error| error.to_string())?;
            let accept = CString::new(accept).map_err(|error| error.to_string())?;
            let mut length = 0_u32;
            let mut status = 0_u32;
            // SAFETY: The pointers are valid for the duration of this synchronous JSPI import.
            let bytes = unsafe {
                uv_js_fetch(url.as_ptr(), accept.as_ptr(), &mut length, &mut status)
            };
            if bytes.is_null() {
                return Err("fetch returned a null body".to_string());
            }
            let length = usize::try_from(length).map_err(|error| error.to_string())?;
            // SAFETY: JavaScript allocated exactly `length` bytes using Emscripten's malloc.
            let body = unsafe { Vec::from_raw_parts(bytes, length, length) };
            let status = u16::try_from(status).map_err(|error| error.to_string())?;
            Ok((status, body))
        }
    }

    fn initialize_tracing() {
        static TRACING: Once = Once::new();

        TRACING.call_once(|| {
            let filter = tracing_subscriber::filter::Targets::new()
                .with_target("uv_resolver", tracing::level_filters::LevelFilter::DEBUG)
                .with_default(tracing::level_filters::LevelFilter::WARN);
            let _ = tracing_subscriber::registry()
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_ansi(false)
                        .without_time()
                        .with_target(true)
                        .with_level(true)
                        .with_writer(std::io::stderr)
                        .with_filter(filter),
                )
                .try_init();
        });
    }

    fn output(json: String) -> *mut c_char {
        CString::new(json).unwrap_or_default().into_raw()
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn uv_resolve(input_json: *const c_char) -> *mut c_char {
        initialize_tracing();
        if input_json.is_null() {
            return output(ResolveOutput::error("input must not be null".to_string()).to_json());
        }
        // SAFETY: The JavaScript wrapper allocates a NUL-terminated input string for this call.
        let input = unsafe { CStr::from_ptr(input_json) };
        match input.to_str() {
            Ok(input) => output(resolve_json(input, Arc::new(JsFetch))),
            Err(error) => output(ResolveOutput::error(error.to_string()).to_json()),
        }
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn uv_free(value: *mut c_char) {
        if value.is_null() {
            return;
        }
        // SAFETY: `value` is produced by `CString::into_raw` in `uv_resolve` and is freed once.
        let _ = unsafe { CString::from_raw(value) };
    }
}

#[cfg(target_os = "emscripten")]
fn main() {}
