# micropip-uv-resolver

**Experimental.** A [micropip](https://github.com/pyodide/micropip) resolver backed by
[uv](https://github.com/astral-sh/uv)'s resolver, for Pyodide. uv's resolver is an
extension module of the package (an Emscripten side module, built from `uv/`, which
started as the [uv-emscripten](https://github.com/ryanking13/uv-emscripten) PoC). It plugs
into micropip through `Client.resolver`, so micropip still installs the packages; uv only
decides which ones.

Unlike micropip's built-in resolver, uv backtracks. For example, for
`["fastapi==0.110.0", "starlette>=0.36"]` it picks `starlette 0.36.3` for both, where
micropip's resolver keeps the newest starlette and warns.

`UvResolver` resolves from **package indexes only**: it doesn't use Pyodide's lock file
(`"PYODIDE"` in the index URLs is skipped). Packages need a pure Python or
`pyemscripten_2026_0` wheel on the index; e.g. `requests` and `pydantic` work from PyPI
(charset-normalizer and pydantic-core publish pyemscripten wheels), `numpy` and
`markupsafe` don't.

## Requirements

- **micropip 0.12.0** or later: needs the resolver contract (`Client.resolver`,
  `ResolveRequest`, `Resolution`), `micropip.sources.ordered_sources()` and
  `ResolveRequest.installed`.
- A runtime with **WebAssembly JSPI** (`WebAssembly.Suspending`): recent Chrome, Node.js 25+.
  uv's fetches wait for micropip's async fetches with `pyodide.ffi.run_sync`.
- **Pyodide 314** (Python 3.14, `pyemscripten_2026_0`) or later. Older Pyodide versions
  are not supported. uv doesn't know this platform yet; `uv/patches/uv.patch` adds
  `wasm32-pyodide2026`.

## Usage

Install the Pyodide wheel (`micropip_uv_resolver-*-cp314-abi3-pyemscripten_2026_0_wasm32.whl`,
see [Building](#building)), then:

```python
import micropip
from micropip_uv_resolver import UvResolver

micropip.default_client.resolver = UvResolver
await micropip.install("fastapi")
```

A separate client works the same way: `micropip.Client(resolver=UvResolver)`. Settings go
through `functools.partial`, e.g. `functools.partial(UvResolver, cache=None)`.

`UvResolver` falls back to micropip's resolver when it can't suspend for a fetch (no JSPI,
`pyodide.ffi.can_run_sync()` is false), for requirements uv can't handle yet (direct URLs, `emfs:`, `file:`), and
when the index URLs have no package index (e.g. `index_urls=["PYODIDE"]`).

How it works:

- `micropip_uv_resolver._uv.resolve(request_json, fetch)` runs uv's resolver and calls
  `fetch(url, accept)` for every index page and wheel metadata. `UvResolver`'s `fetch`
  waits for micropip's async fetch with `pyodide.ffi.run_sync`: JSPI suspends the whole
  stack, including the extension module, and other asyncio tasks run in the meantime.
  The extension is built with unwinding panics, so a bug in uv raises an exception
  instead of aborting Pyodide.
- uv's index requests are answered with pages built from micropip's
  `ordered_sources(index_urls)` (without the lock file), so index URLs and
  `micropip.sources.Source` plugins work as with micropip's resolver. Other requests
  (PEP 658 metadata) go through micropip's compatibility layer, so custom layers and
  `credentials` apply.
- uv only considers wheels (no sdists), since nothing can be built here.
- uv asks for project pages and metadata one at a time (prefetching is disabled in the
  patched solver), and almost all of the time is spent waiting for them. While it waits,
  `UvResolver` fetches what uv will likely ask for next, concurrently: for each project
  page, the metadata of the wheel uv will most likely pick (the installed version, or the
  newest compatible one allowed by the requirements seen so far), and for each wheel's
  metadata, the project pages of its dependencies. With this, resolutions take about as
  long as with micropip's resolver.
- Project pages and wheel metadata are kept across resolutions (wheel metadata until
  evicted, pages for 5 minutes), so the next `micropip.install` in a session fetches
  little or nothing: resolving `fastapi` again takes 0.26 s with no fetches, instead of
  0.78 s with 22. All `UvResolver`s share one `Cache` by default; pass
  `UvResolver(..., cache=Cache(...))` for your own, or `cache=None` to disable it.
- For wheels whose index doesn't serve their metadata separately (PEP 658), e.g. a
  Simple HTML index or a `Source` plugin, `UvResolver` reads `.dist-info/METADATA` from
  the wheel with HTTP range requests (the end of the zip, then the METADATA entry). If
  the wheel's size isn't known or the server doesn't answer range requests, it downloads
  the whole wheel and reuses it when installing.
- Installed packages (`ResolveRequest.installed`) are preferences too; packages that are
  already installed at the resolved version are skipped, and a different version raises
  "already installed" unless `reinstall=True`, like micropip.
- The result is a `micropip.resolution.Resolution` (with `requested_by`), installed by
  `Client.install_resolution()`.

## Repository layout

```
micropip_uv_resolver/   The Python package: UvResolver (micropip side)
uv/                     uv's resolver for hosts that provide the I/O (see uv/README.md)
  crates/uv-resolver-core/  resolve(request, fetch): the provider and the uv setup, no I/O
  crates/uv-resolver-py/    the extension module micropip_uv_resolver._uv (PyO3)
  crates/uv-resolver-wasm/  a standalone JS module (uv-resolver.mjs, JSPI fetch import)
  patches/uv.patch          changes to uv, applied to a checkout of uv at a pinned commit
  vendor/                   crates.io crates with small emscripten fixes
  web/uv-resolver.mjs       the JS wrapper around the JS module (also a demo site)
  scripts/                  setup (uv checkout, crates) and build of the JS module
scripts/                build-wheel.sh (the Pyodide wheel), build-wheels.sh, build-uv.sh
tests/                  scenarios against micropip's resolver, host tests, JS module test
```

`uv-resolver-core` doesn't depend on Emscripten or Python: the same resolver can back a
JS package (`uv-resolver-wasm`, the JS module) or a native Python build of
`uv-resolver-py` (with a blocking `fetch`).

This repository is the source of truth for all of it; uv itself is checked out at the
commit pinned in `uv/scripts/setup.sh`.

## Building

The Pyodide wheel (2.1 MB):

```sh
./scripts/build-wheel.sh     # -> dist/pywheels/micropip_uv_resolver-...-pyemscripten_2026_0_wasm32.whl
```

The first run checks out uv into `uv/uv-src` and applies `uv/patches/uv.patch` (a fresh
build needs ~15 GB), copies `uv/crates/*` into uv's workspace, and installs Pyodide 314's
cross-build environment and Emscripten 5.0.3 with
[pyodide-build](https://github.com/pyodide/pyodide-build). The extension is built with
uv's Rust toolchain (1.98.1; uv needs a newer one than Pyodide's default) and Pyodide's
flags, plus `--cfg=tokio_unstable` (`[tool.pyodide.build]` in `pyproject.toml`).

The standalone JS module (`dist/uv/uv-resolver.mjs`, for `tests/fetch-error.mjs` and a
future JS package) is built with `./scripts/build-uv.sh`, which installs its own emsdk
(6.0.10) into `uv/emsdk`. To use an existing one: `EMSDK_DIR=/path/to/emsdk`.

## Tests

```sh
./scripts/build-wheels.sh    # micropip 0.12.0 (or MICROPIP_DIR=/path/to/micropip) + this package
./scripts/get-pyodide.sh     # Pyodide 314 (npm package) into build/pyodide
node tests/run.mjs           # or PYODIDE_DIR=/path/to/pyodide
PYTHONPATH=. uv run --no-project --python 3.14 --with pytest --with micropip pytest tests   # host tests
./scripts/build-uv.sh && node tests/fetch-error.mjs   # the JS module
```

`tests/scenarios.py` resolves the same requirements with uv and with micropip's
resolver, from PyPI only, and checks the results: pure Python packages and pyemscripten
wheels on PyPI, a case that needs backtracking, packages without a usable wheel
(including regex, which used to hang), an index without PEP 658 metadata, the cache
across resolutions, that the lock file isn't used, installing and importing what uv
resolved, installed packages and `reinstall`, and the fallback without JSPI.
`tests/fetch-error.mjs` checks that the JS module still works after the host fetch throws.
`tests/test_wheel_metadata.py`, `tests/test_lookahead.py` and `tests/test_cache.py` test
reading METADATA with range requests, the lookahead's guesses and the cache, on the host.

## Known limitations

- **The standalone JS module** (`uv/crates/uv-resolver-wasm`) is still built with
  `panic = "abort"`: a panic inside uv makes it unusable until the page or process is
  reloaded. The Python extension is built with unwinding panics and isn't affected.
- **No lock file**: packages that only Pyodide's lock file provides (e.g. `numpy`,
  `markupsafe`, so also `flask`) can't be resolved with `UvResolver` from PyPI.
- Uses micropip's vendored `packaging` (`micropip._vendored...`) so that `Version` types
  match micropip's.

See [docs/NOTES.md](docs/NOTES.md) for the results, the findings, and how the
patches to uv could be upstreamed.
