# Notes: plugging uv's resolver into micropip

Checks that micropip's resolver contract (`Resolver(compat_layer, request).resolve() -> Resolution`,
micropip#320–#324) is enough to plug in uv's resolver compiled to Emscripten. Not a PR.

## Status of the micropip side

The micropip changes this needs are released in micropip 0.12.0:
the resolver contract (#320), `FetchResponse.status` (#321), `LockedPackage.requires`
(#322), `sources.ordered_sources()` (#323), downloading separated from resolving (#324),
no duplicate selections (#326), `LockFile.__iter__` (#327, used for the lock file
preferences) and `ResolveRequest.installed` (#328, used for installed packages).

## How it fits together

- uv's resolver is the extension module `micropip_uv_resolver._uv` (`uv/crates/uv-resolver-py`, PyO3 over `uv/crates/uv-resolver-core`), an Emscripten side module in the Pyodide wheel. It calls a Python `fetch(url, accept)`, which waits for micropip's async fetch with `pyodide.ffi.run_sync`: JSPI suspends the stack, including the side module's frames, and the lookahead's asyncio tasks run meanwhile. Use it with `Client(resolver=UvResolver)` (micropip#330).
  - Built with pyodide-build (maturin) for Pyodide 314: Emscripten 5.0.3 and Pyodide's flags, but uv's Rust toolchain (1.98.1; uv's MSRV is 1.96, Pyodide's default is 1.93), and `--cfg=tokio_unstable` through `[tool.pyodide.build] rustflags` (pyodide-build's rustflags replace those of uv's `.cargo/config.toml`).
  - `panic = "unwind"` for the extension (uv's release profile aborts): PyO3 raises a panic as `PanicException`, and the module keeps working. No JS exception goes through Rust frames on this path (a failed `run_sync` is a Python exception), so the problem of finding 5 doesn't apply.
  - The crates are copied (rsync), not linked, into uv's workspace: maturin resolves links and would find a crate outside the workspace.
  - The earlier JS module (`uv/crates/uv-resolver-wasm`, loaded with `load_uv()`) stays as the basis for a JS package, over the same core.
- Changes to the uv-emscripten PoC for micropip (in `uv/crates/uv-resolver-wasm` and `uv/web/uv-resolver.mjs`, nothing in uv):
  - input: `index_url` (instead of hard-coded PyPI), `preferences`
  - output: the selected wheel's `url`, `filename`, `sha256`
  - `fetch.js` calls a host-provided `globalThis.__uvFetch(url, accept)` if present, and never throws into wasm
  - wheels only (`NoBuild::All`): an sdist can't be built here, and was otherwise selected without metadata
- micropip side (`UvResolver`):
  - uv's index URL is `micropip://project`. micropip answers `micropip://project/<name>/` with a PEP 691 page built from `micropip.sources.ordered_sources()` (so Source plugins work), and every other request goes through `compat_layer.fetch()` (so custom compat layers and credentials work).
  - **The lock file is not used**: `"PYODIDE"` is skipped in the index URLs, and with no package index left it falls back to micropip's resolver. An earlier version showed lock file packages to uv as virtual wheels and expressed micropip's "lock file first" rule (#314) as uv preferences; that only approximated micropip's behavior (uv also resolved the lock file packages' dependencies, which micropip leaves to `pyodide.loadPackage`), so it was dropped.
  - uv's output becomes a `Resolution` (wheels not downloaded; `requested_by` from uv's graph). micropip's `install_resolution()` installs it unchanged.

## Results (node 25, Pyodide 314.0.8)

Only Pyodide 314 (Python 3.14, `pyemscripten_2026_0`) and later are supported. An earlier
run on Pyodide 0.29.5 (with the lock file) found the greedy resolver bugs below (fixed in micropip#326).
Both resolvers use `index_urls=["PYPI"]`:

| Scenario | uv | micropip (greedy) |
|---|---|---|
| `requests`, `httpx` | same packages (charset-normalizer: pyemscripten wheel on PyPI), 1.8 s | same, 0.7 s |
| `pydantic` | same packages (pydantic-core: pyemscripten wheel on PyPI), 0.8 s | same, 0.5 s |
| `fastapi==0.110.0`, `starlette>=0.36` | **consistent**: starlette 0.36.3, 1.8 s | keeps starlette 1.10.0 and warns, 0.8 s |
| `markupsafe` | "no usable wheels" (only native wheels and an sdist) | — |
| `regex` | **hangs** (see finding 8) | — |
| install + import `requests` | works | — |

## Findings

### For micropip
1. ~~`LockFile` can't be enumerated.~~ Done: `LockFile.__iter__` (micropip#327).
2. **Greedy resolver bugs found by the comparison:**
   - the same lock file package can be added twice (`markupsafe`), like the index race fixed in #313;
   - no conflict detection between a pinned dependency and a lock file version (two `starlette` versions installed).

   Both fixed in micropip#326 (a conflict now keeps the first selection with a warning).
3. ~~Installed packages~~ Done: `ResolveRequest.installed` (micropip#328). They are passed to uv as preferences; a resolved version that differs from the installed one raises "already installed" unless `reinstall=True`, like micropip.
4. ~~**Performance**: uv was 2–3x slower.~~ Measured: over 95% of a resolution was waiting for fetches, which uv makes one at a time (prefetching is disabled on emscripten in the patch); uv's own work and the wasm → JS → Python crossings were ~0.04 s. `UvResolver` now looks ahead (`_lookahead.py`): while uv waits, it fetches the metadata of the wheel uv will likely pick from each page, and the pages of that wheel's dependencies, concurrently. requests + httpx went from 1.7 s to ~0.5 s; uv and micropip's resolver now take about the same time (0.5–1 s for the scenarios; whichever runs first pays for a cold network). `load_uv()` also instantiates the wasm up front. A `Cache` shared across resolutions keeps wheel metadata (immutable per URL) and project pages (5 minutes): resolving `fastapi` a second time takes 0.26 s with no fetches, instead of 0.78 s with 22. Parsing pages and serializing them for uv is small (~0.05 s even with pydantic-core's 15,000 files).

### For the PoC
5. ~~**The module is unusable after a JS exception.**~~ Fixed in `fetch.js`. A JS exception thrown into wasm unwound the Rust frames without running destructors (`panic = "abort"`, so there are no landing pads). futures' `block_on` stayed marked as entered, the next call panicked with "cannot execute `LocalPool` executor from within another executor", the module aborted, and every later call failed with `RuntimeError: unreachable`. `fetch.js` now returns a null body (a failed fetch) instead of throwing; `tests/fetch-error.mjs` covers it. A panic inside uv still aborts the module; building with `panic = "unwind"` and `catch_unwind` in `uv_resolve`, or re-creating the module, would handle that.
6. ~~**Preferences aren't always honored**~~ (Pyodide 0.29 only). On 0.29.5, `anyio` came from PyPI (4.14.2) although the lock file's 4.9.0 satisfies the requirements. uv did pick 4.9.0 first, but its lock file dependencies go `anyio` → `ssl` (an unvendored stdlib module) → `libopenssl` (a shared library), and `libopenssl`'s version `1.1.1w` isn't PEP 440, so uv couldn't read its virtual wheel and backtracked out of `ssl` and `anyio` 4.9.0. Pyodide 314's lock file has no stdlib modules and no versions that aren't PEP 440, so this doesn't happen there.
7. ~~Wheels without PEP 658 metadata are "unavailable"~~ Done, on the micropip side: `UvResolver` marks them as having metadata in the pages it gives uv, and answers uv's `.metadata` requests by reading `.dist-info/METADATA` from the wheel with range requests (`FetchOptions.headers` for `Range`, `FetchResponse.status` for 206, micropip#321), or by downloading the wheel if the size isn't known or ranges aren't supported. No change in uv: its range reader (`astral_async_http_range_reader`) would need reqwest and a `spawn_local` fix on emscripten. For requests from an index without metadata: 5 range requests, one per wheel (all under 64 KB).
8. ~~**uv hangs on `regex` from PyPI.**~~ Fixed in `patches/uv.patch`. regex has 361 versions without a usable wheel, so uv rules them out one by one, and each step narrows regex's range. `pre_visit` sends a `Request::Prefetch` for every new range with `blocking_send` on the request channel (capacity 300). Natively the fetcher drains it on another thread. In the patched solver the fetcher runs in the solver's task (`try_join!`), so it only runs while the solver awaits, and these steps never await (the metadata is already there): the 301st prefetch parked the solver on a full channel forever (the tokio fork's JSPI park, on a promise nothing resolves). On emscripten the channel now has `Semaphore::MAX_PERMITS` capacity, so sends never block; regex fails with "no usable wheels" in about 1 s. Found with a wasm build keeping function names (`--profiling-funcs`, no strip) and a log in `emscripten_promise_await_unchecked`: the stack was `uv_resolve` → `pre_visit` → `block_on(Sender::send)`.

## Upstreaming the PoC's patches

### 1. Dependency forks (`[patch.crates-io]` git entries): wait for releases
| Patch | Why | Path |
|---|---|---|
| `libc` from git (`libc-0.2` branch) | unreleased emscripten fixes | drop when the next libc 0.2 release has them |
| `tokio`, `tokio-macros`, `mio` from guybedford's `*-cf.emscripten` tags | emscripten support (single-threaded runtime, I/O) | depends on tokio/mio accepting emscripten support; outside uv. Track upstream PRs. |
| `.cargo/config.toml`: `--cfg=tokio_unstable`, wasm exception flags | needed by the tokio fork and Rust's wasm EH | belongs to the wasm build (the PoC crate / CI), or a `[target.wasm32-unknown-emscripten]` section in uv if uv adds an emscripten CI job |

### 2. Vendored crates: small, independent PRs (easiest)
| Crate | Fix | Upstream |
|---|---|---|
| `astral-tokio-tar` | `cfg(unix)` and `cfg(wasm32)` both match on emscripten → exclude wasm32 from unix-only helpers | astral-sh (owned by Astral, easy) |
| `astral_async_http_range_reader` | `tokio::spawn` needs `Send`; use `spawn_local` on emscripten | astral-sh (owned by Astral). Only matters once range requests are used. |
| `reqsign-core` | duplicate `home_dir` (same cfg overlap); `jwt` gated off wasm32 although it builds | apache/opendal (reqsign) |
| `wasmtimer` | newer wasm-bindgen needs `UnwindSafe` closures → `AssertUnwindSafe` | wasmtimer-rs; not emscripten-specific |

### 3. uv: the Pyodide 2026 platform (small, independent)
- `wasm32-pyodide2026` target triple (Pyodide 314, Python 3.14), mapped to `Os::PyEmscripten { major: 2026, minor: 0 }`, which uv already has with its tags (`pyemscripten_2026_0_wasm32`). Emscripten 5.0.3 for the markers. Also in `uv.schema.json`. Upstream uv main only has 2024 and 2025.

### 4. uv: making the resolver usable from a custom provider (good case for upstream)
- `RegistryClient::from_pypi_files` (`SimpleDetailMetadata::from_pypi_files`), `OwnedArchive::from_unarchived`, `VersionMap::from_simple_metadata` made `pub`.
- uv already has `Resolver::new_custom_io` for custom I/O, but a custom `ResolverProvider` can't build a `VersionMap` from an index page without these. That's an argument for upstreaming independent of wasm: "make `new_custom_io` usable".

### 5. uv: compiling for emscripten (plausible, needs a CI target)
- `tokio` `process`/`signal` and `nix` features moved to target-specific deps (`uv-auth`, `uv-build-frontend`, `uv-installer`, `uv`, `uv-unix`); the subprocess keyring provider stubbed on emscripten.
- `#[async_trait]` → `async_trait(?Send)` on emscripten for the auth and client middleware (single-threaded runtime).
- Small, cfg-gated, no behavior change on native. Likely acceptable if uv wants to keep emscripten building, which would need a CI job to not regress.

### 6. uv: running the solver without a thread (hardest; needs design discussion)
- The patch makes `solve`, `choose_version*`, `get_dependencies*` `async` **on all targets**, replaces `wait_blocking()` with an async `wait()`, runs the solver in-task on emscripten (no thread), and disables prefetching there. On native it keeps the thread and wraps `solve` in `block_on`.
- Touches uv's hot path; maintainers would need to accept async in the solver (or a cfg'd variant, which duplicates code). Best started as an issue describing the use case (micropip/Pyodide), with numbers showing no native regression.
- Disabling prefetching made uv slow (finding 4); `UvResolver` makes up for it on the micropip side. A single-threaded prefetch (spawn_local) in uv would be the upstream way.
- Running the fetcher in the solver's task also means the solver must never block on the request channel: the patch makes the channel's capacity unbounded on emscripten (finding 8). An async solver upstream would rather `send().await`.

### Suggested order
1. uv: the `wasm32-pyodide2026` target (needed to run on Pyodide 314 at all)
2. Vendored crate PRs (astral-sh ones first)
3. uv: public constructors for custom providers (useful beyond wasm)
4. uv: cfg gates / `?Send` for emscripten, with a CI build job
5. uv: async solver — open an issue first
6. Drop git forks as tokio/mio/libc release emscripten support
