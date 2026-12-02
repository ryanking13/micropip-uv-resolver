# ruff: noqa: F704  (top-level await: run with pyodide.runPythonAsync)
# Scenarios comparing UvResolver with micropip's default resolver. Run with `node tests/run.mjs`.
#
# UvResolver only uses package indexes (not the lock file), so the comparisons
# resolve from PyPI only (index_urls=["PYPI"]) with both resolvers.
import asyncio
import dataclasses
import functools
import time

import micropip
from micropip.sources import IndexSource
import micropip_uv_resolver
from micropip_uv_resolver import Cache, UvResolver, is_supported

assert is_supported(), "JSPI is unavailable"

PYPI = {"index_urls": ["PYPI"]}


def UvClient():
    return micropip.Client(resolver=UvResolver)


DefaultClient = micropip.Client


def summary(resolution):
    wheels = sorted(f"{w.name}=={w.version}" for w in resolution.wheels)
    locked = sorted(f"{p.name}=={p.version} (lock file)" for p in resolution.lockfile_packages)
    return wheels + locked


def names(resolution):
    return {w.name for w in resolution.wheels} | {p.name for p in resolution.lockfile_packages}


async def resolve_both(title, requirements, **kwargs):
    print(f"\n=== {title}: {requirements} {kwargs or ''}")
    results = {}
    for label, client in (("uv", UvClient()), ("micropip", DefaultClient())):
        start = time.perf_counter()
        resolution = await client.resolve(requirements, **kwargs)
        print(f"[{label}] {time.perf_counter() - start:.2f}s: {', '.join(summary(resolution))}")
        results[label] = resolution
    return results["uv"], results["micropip"]


# 1. Pure Python packages, and a pyemscripten wheel on PyPI (charset-normalizer)
uv, mp = await resolve_both("PyPI", ["requests", "httpx"], **PYPI)
assert names(uv) == names(mp), (names(uv), names(mp))
assert not uv.lockfile_packages
assert any("pyemscripten" in w.filename for w in uv.wheels if w.name == "charset-normalizer")
assert uv.requested_by["urllib3"] == ["requests"]

# 2. A binary dependency with a pyemscripten wheel on PyPI (pydantic-core)
uv, mp = await resolve_both("binary wheel on PyPI", ["pydantic"], **PYPI)
assert names(uv) == names(mp), (names(uv), names(mp))
assert any("pyemscripten" in w.filename for w in uv.wheels if w.name == "pydantic-core")

# 3. fastapi 0.110.0 pins starlette<0.37. uv backtracks to a consistent set;
#    micropip's resolver keeps the newest starlette with a warning.
uv, mp = await resolve_both("backtracking", ["fastapi==0.110.0", "starlette>=0.36"], **PYPI)
uv_starlette = [w.version for w in uv.wheels if w.name == "starlette"]
assert len(uv_starlette) == 1 and str(uv_starlette[0]).startswith("0.36"), uv_starlette
assert len([w for w in mp.wheels if w.name == "starlette"]) == 1

# 4. No usable wheel on the index (only native wheels and sdists). regex has
#    hundreds of such versions: uv used to hang on it (a full request channel
#    in the patched solver), so it runs with a timeout.
for name in ["markupsafe", "regex"]:
    print(f"\n=== no usable wheel: [{name!r}]")
    try:
        await asyncio.wait_for(UvClient().resolve([name], **PYPI), timeout=60)
    except ValueError as e:
        assert "no usable wheels" in str(e), str(e)
        print("  [uv]", str(e).splitlines()[0][:120])
    else:
        raise AssertionError("expected 'no usable wheels'")


# 5. An index without PEP 658 metadata: UvResolver reads METADATA from the
#    wheels with range requests, and installs them as usual.
class NoMetadataSource(IndexSource):
    """PyPI, without the metadata of the files."""

    async def get_project(self, name, fetch):
        page = await super().get_project(name, fetch)
        if page is not None:
            page.files = [dataclasses.replace(f, core_metadata=None) for f in page.files]
        return page


class RecordingLayer(type(micropip.default_client.compat_layer)):
    def __init__(self):
        super().__init__()
        self.requests = []

    async def fetch(self, url, options):
        response = await super().fetch(url, options)
        self.requests.append((url, options.headers.get("Range"), response.status))
        return response


print("\n=== index without PEP 658 metadata: ['requests']")
layer = RecordingLayer()
# No cache: the wheels' metadata is cached from the resolutions above
client = micropip.Client(layer, resolver=functools.partial(UvResolver, cache=None))
no_metadata = [NoMetadataSource("PYPI")]
resolution = await client.resolve(["requests"], index_urls=no_metadata)
uv_pypi = await UvClient().resolve(["requests"], **PYPI)
assert summary(resolution) == summary(uv_pypi), (summary(resolution), summary(uv_pypi))
assert not any(url.endswith(".metadata") for url, _, _ in layer.requests)
ranged = [(url, status) for url, range_, status in layer.requests if range_]
assert ranged and all(status == 206 for _, status in ranged), layer.requests
downloaded = sum(len(w.data) for w in resolution.wheels if w.downloaded)
print(
    f"  {len(ranged)} range requests, {len(resolution.wheels)} wheels, none downloaded: {downloaded == 0}"
)
assert downloaded == 0

# 6. A cache shared across resolutions: the next resolution fetches nothing
print("\n=== cache across resolutions: ['fastapi']")
cache = Cache()
timings = []
for attempt in range(2):
    layer = RecordingLayer()
    client = micropip.Client(layer, resolver=functools.partial(UvResolver, cache=cache))
    start = time.perf_counter()
    resolution = await client.resolve(["fastapi"], **PYPI)
    timings.append(time.perf_counter() - start)
    print(
        f"  [{attempt + 1}] {timings[-1]:.2f}s, {len(layer.requests)} fetches, {len(resolution.wheels)} wheels"
    )
assert len(layer.requests) == 0, layer.requests
assert timings[1] < timings[0]

# 7. The lock file is not used: the default index URLs resolve from PyPI only,
#    and index URLs without a package index fall back to micropip's resolver.
print("\n=== the lock file is not used")
resolution = await UvClient().resolve(["httpx"])
assert names(resolution) and not resolution.lockfile_packages
print("  default index URLs ->", ", ".join(summary(resolution)))
resolution = await UvClient().resolve(["numpy"], index_urls=["PYODIDE"])
assert [p.name for p in resolution.lockfile_packages] == ["numpy"]
print("  index_urls=['PYODIDE'] -> micropip's resolver:", ", ".join(summary(resolution)))

# 8. Install what uv resolved, and use it
print("\n=== install with UvResolver")
client = UvClient()
resolution = await client.resolve(["requests"], **PYPI)
results = [r async for r in client.install_resolution(resolution)]
for r in results:
    print(f"  {r.name}=={r.version} from {r.source}: {'ok' if r.ok else r.error}")
assert all(r.ok for r in results)
import requests  # noqa: E402

print("  imported requests", requests.__version__)

# 9. Installed packages (ResolveRequest.installed)
print("\n=== installed packages")
resolution = await client.resolve(["requests"], **PYPI)
assert summary(resolution) == [], summary(resolution)
print("  requests again -> nothing to install")
try:
    await client.resolve(["urllib3<2"], **PYPI)
except ValueError as e:
    assert "already installed" in str(e)
    print("  urllib3<2 ->", str(e)[:120])
else:
    raise AssertionError("expected 'already installed'")
resolution = await client.resolve(["urllib3<2"], reinstall=True, **PYPI)
assert [w.version.major for w in resolution.wheels if w.name == "urllib3"] == [1]
print("  urllib3<2, reinstall=True ->", summary(resolution))

# 10. Fallback to micropip's resolver without JSPI (simulated)
print("\n=== fallback")
micropip_uv_resolver.is_supported = lambda: False
try:
    resolution = await UvClient().resolve(["httpx"], **PYPI)
finally:
    micropip_uv_resolver.is_supported = is_supported
assert "httpx" in names(resolution)
print("  without JSPI -> micropip's resolver:", ", ".join(summary(resolution)))

# 11. A panic in uv is an exception (the extension unwinds), and uv still works after it
print("\n=== panic")
from micropip_uv_resolver import _uv  # noqa: E402

try:
    _uv._panic_for_tests()
except BaseException as e:  # noqa: BLE001  (pyo3_runtime.PanicException is a BaseException)
    assert type(e).__name__ == "PanicException", repr(e)
    print("  raised", type(e).__name__)
else:
    raise AssertionError("expected a PanicException")
resolution = await UvClient().resolve(["six"], **PYPI)
assert names(resolution) == {"six"}, names(resolution)
print("  and resolves afterwards:", ", ".join(summary(resolution)))

print("\nAll scenarios passed")
