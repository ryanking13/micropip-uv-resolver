"""
A micropip resolver backed by uv's resolver, for Pyodide.

Experimental. See README.md.

Usage, in Pyodide::

    import micropip
    from micropip_uv_resolver import UvResolver

    micropip.default_client.resolver = UvResolver
    await micropip.install("fastapi")

How it fits together:

- uv's resolver is the extension module ``micropip_uv_resolver._uv``, built
  from ``uv/`` in this repository (an Emscripten side module, like any Pyodide
  extension). It calls back into Python to fetch, and the callback waits for
  micropip's async fetches with ``pyodide.ffi.run_sync`` (JSPI), so other
  asyncio tasks keep running meanwhile.
- uv's index requests go to ``micropip://project/<name>/``. They are answered
  with a PEP 691 page built from ``micropip.sources.ordered_sources()``, so
  index URLs and Source plugins work. Every other request (PEP 658 metadata)
  goes through the compatibility layer, so custom layers and credentials apply.
- The lock file (``"PYODIDE"`` in the index URLs) is not used: packages come
  only from the package indexes. If the index URLs have no package index, it
  resolves with micropip's resolver.
- Installed packages (``ResolveRequest.installed``) are passed as preferences,
  and packages whose installed version is resolved are skipped.
- Requirements uv can't handle yet (direct URLs, ``emfs:``, ``file:``), and
  runtimes that can't suspend for a fetch (no JSPI), use micropip's resolver.
"""

import json
import sys
import sysconfig
from typing import Any

from micropip._compat import CompatibilityLayer
from micropip.resolution import Resolution, ResolveRequest
from micropip.resolver import Resolver
from micropip.sources import LockFileSource, ordered_sources
from micropip.wheelinfo import WheelInfo

from ._cache import MISSING, Cache
from ._lookahead import Lookahead
from ._wheel_metadata import read_wheel_metadata

# micropip vendors packaging; use the same copy so that types (Version) match
from micropip._vendored.packaging.src.packaging.requirements import Requirement
from micropip._vendored.packaging.src.packaging.utils import canonicalize_name
from micropip._vendored.packaging.src.packaging.version import Version

__all__ = ["Cache", "UvResolver", "is_supported"]

PROJECT_PREFIX = "micropip://project"


def is_supported() -> bool:
    """
    Whether UvResolver can resolve with uv here: in Pyodide, where the fetch
    callback can wait for an async fetch (``pyodide.ffi.can_run_sync``, JSPI).
    """
    try:
        from pyodide.ffi import can_run_sync
    except ImportError:
        return False
    return can_run_sync()


def _abi_version() -> str:
    """The PyEmscripten platform version of the runtime, e.g. ``2026_0`` (Pyodide 314)."""
    return sysconfig.get_config_var("PYEMSCRIPTEN_PLATFORM_VERSION")


def _python_platform() -> str:
    """uv's name for the Pyodide platform, e.g. ``wasm32-pyodide2026``."""
    return f"wasm32-pyodide{_abi_version().split('_')[0]}"


def _python_version() -> str:
    return f"{sys.version_info.major}.{sys.version_info.minor}"


def _is_url_requirement(requirement: str) -> bool:
    return " @ " in requirement or requirement.endswith(".whl") or ":" in requirement


DEFAULT_CACHE = Cache()
"""The cache UvResolver uses unless it's given one."""


def _cache_key(source: Any) -> Any:
    """
    A key for ``source`` in the page cache: its type and the source itself if
    it is hashable (e.g. an IndexSource), or its id. The type matters because a
    subclass of IndexSource compares equal to an IndexSource with the same URL.
    """
    try:
        hash(source)
    except TypeError:
        return id(source)
    return (type(source), source)


class UvResolver(Resolver):
    """
    A :class:`micropip.resolver.Resolver` that resolves with uv.

    Use it as the resolver of a client::

        client = micropip.Client(resolver=UvResolver)

    Without JSPI (see :func:`is_supported`), it resolves with micropip's resolver.

    Project pages and wheel metadata are kept across resolutions in ``cache``
    (a :class:`Cache`, by default one shared by all UvResolvers), so that the
    next ``micropip.install`` doesn't fetch them again. ``cache=None`` disables it.
    """

    def __init__(
        self,
        compat_layer: CompatibilityLayer,
        request: ResolveRequest | None = None,
        *,
        cache: Cache | None = DEFAULT_CACHE,
    ) -> None:
        super().__init__(compat_layer, request)
        self.cache = cache
        # Wheels whose index doesn't serve their metadata (PEP 658): URL -> size
        self._without_metadata: dict[str, int | None] = {}
        # Wheels downloaded to read their metadata, reused when installing
        self._downloaded: dict[str, bytes] = {}

    async def resolve(self) -> Resolution:
        requirements = self.request.requirements
        if (
            not is_supported()
            or any(_is_url_requirement(r) for r in requirements)
            or not self._index_groups()
        ):
            return await super().resolve()

        from . import _uv

        installed = {} if self.request.reinstall else self._installed()
        self._lookahead = Lookahead(
            self._project_page,
            self._fetch_metadata,
            installed,
            ".".join(map(str, sys.version_info[:3])),
        )
        self._lookahead.start(list(requirements))

        request = json.dumps(
            {
                "requirements": list(requirements),
                "python_version": _python_version(),
                "python_platform": _python_platform(),
                "index_url": PROJECT_PREFIX,
                "preferences": self._installed_preferences(),
            }
        )
        try:
            # Blocks until uv is done; each fetch suspends the stack (JSPI)
            # while micropip fetches, and the lookahead's tasks run meanwhile.
            output = _uv.resolve(request, self._fetch_sync)
        except BaseException as e:
            # A panic in uv: pyo3_runtime.PanicException, a BaseException
            if type(e).__name__ != "PanicException":
                raise
            raise RuntimeError(f"uv's resolver failed: {e}") from e
        finally:
            self._lookahead.cancel()

        result = json.loads(output)
        if not result["ok"]:
            raise ValueError(result["error"])
        return self._to_resolution(result)

    # -- uv's result -> micropip ---------------------------------------------

    def _installed(self) -> Any:
        if self.request.installed is not None:
            return self.request.installed
        from micropip.package_manager import InstalledPackages

        return InstalledPackages()

    def _to_resolution(self, result: dict) -> Resolution:
        wheels: list[WheelInfo] = []
        included: set[str] = set()
        installed = self._installed()

        for pkg in result["packages"]:
            name, version = pkg["name"], pkg["version"]
            installed_version = installed.get(canonicalize_name(name))
            if installed_version == version:
                continue  # Already installed
            if installed_version is not None and not self.request.reinstall:
                raise ValueError(
                    f"{name}=={installed_version} is already installed, but the "
                    f"resolution needs {name}=={version}. Use reinstall=True to replace it."
                )

            included.add(canonicalize_name(name))
            wheel = WheelInfo.from_package_index(
                name=name,
                filename=pkg["filename"],
                url=pkg["url"],
                version=Version(version),
                sha256=pkg.get("sha256"),
                size=None,
            )
            if (data := self._downloaded.get(wheel.url)) is not None:
                wheel.set_data(data)
            wheels.append(wheel)

        return Resolution(
            wheels=wheels,
            reinstall=self.request.reinstall,
            fetch_options=self.request.fetch_options,
            requested_by=self._requested_by(result, included),
        )

    def _requested_by(self, result: dict, included: set[str]) -> dict[str, list[str]]:
        deps = {
            canonicalize_name(p["name"]): [canonicalize_name(d) for d in p["dependencies"]]
            for p in result["packages"]
        }
        requested_by: dict[str, list[str]] = {}
        for requirement in self.request.requirements:
            root = canonicalize_name(Requirement(requirement).name)
            stack, seen = [root], set()
            while stack:
                name = stack.pop()
                if name in seen:
                    continue
                seen.add(name)
                if name in included:
                    requested_by.setdefault(name, []).append(requirement)
                stack.extend(deps.get(name, []))
        return requested_by

    # -- preferences -----------------------------------------------------------

    def _installed_preferences(self) -> list[dict]:
        """Prefer keeping installed versions (uv doesn't see the environment)."""
        if self.request.reinstall:
            return []
        return [{"name": n, "version": v} for n, v in self._installed().items()]

    # -- uv's requests -----------------------------------------------------------

    def _fetch_sync(self, url: str, accept: str) -> tuple[int, bytes]:
        """uv's fetch callback: waits for :meth:`_uv_fetch` (suspending with JSPI)."""
        from pyodide.ffi import run_sync

        return run_sync(self._uv_fetch(url, accept))

    async def _uv_fetch(self, url: str, accept: str) -> tuple[int, bytes]:
        # Never raise: report failures as a failed fetch, so that uv gets a
        # normal result.
        try:
            if url.startswith(PROJECT_PREFIX + "/"):
                name = url[len(PROJECT_PREFIX) + 1 :].strip("/")
                page = await self._lookahead.page(name)
                if page is None:
                    return 404, b""
                return 200, json.dumps(page).encode()

            if url.endswith(".metadata"):
                return 200, await self._lookahead.metadata(url.removesuffix(".metadata"))

            response = await self.fetch(url, {"accept": accept})
            return response.status, response.content
        except Exception:
            return 404, b""

    async def _fetch_metadata(self, wheel_url: str) -> bytes:
        """The metadata of the wheel at ``wheel_url``: from the index (PEP 658), or read from the wheel."""
        if self.cache is not None and (data := self.cache.get_metadata(wheel_url)) is not None:
            return data
        if wheel_url in self._without_metadata:
            data = await self._wheel_metadata(wheel_url)
        else:
            data = (await self.fetch(wheel_url + ".metadata", {})).content
        if self.cache is not None:
            self.cache.put_metadata(wheel_url, data)
        return data

    async def _wheel_metadata(self, url: str) -> bytes:
        """The METADATA of the wheel at ``url``, read with range requests when possible."""
        result = await read_wheel_metadata(self.fetch, url, self._without_metadata[url])
        if result.wheel is not None:
            self._downloaded[url] = result.wheel
        return result.metadata

    def _index_groups(self) -> list:
        """The source groups of the request, in micropip's order, without the lock file."""
        return [
            item
            for item in ordered_sources(self.request.index_urls)
            if not isinstance(item, LockFileSource)
        ]

    async def _project_page(self, name: str) -> dict | None:
        """
        The project as PEP 691 JSON, for uv: the files of the first source group
        (in micropip's order) that has the project. The lock file is skipped.
        """
        groups = self._index_groups()
        key = (tuple(tuple(_cache_key(s) for s in group) for group in groups), name)
        cached = self.cache.get_page(key) if self.cache is not None else MISSING
        if cached is MISSING:
            cached = await self._load_project_page(name, groups)
            if self.cache is not None:
                self.cache.put_page(key, cached)
        page, without_metadata = cached
        self._without_metadata.update(without_metadata)
        return page

    async def _load_project_page(
        self, name: str, groups: list
    ) -> tuple[dict | None, dict[str, int | None]]:
        """The project page, and the wheels on it without metadata (URL -> size)."""
        for group in groups:
            for source in group:
                page = await source.get_project(name, self.fetch)
                if page is not None:
                    break
            else:
                continue
            break
        else:
            return None, {}

        files = []
        without_metadata: dict[str, int | None] = {}
        for f in page.files:
            core_metadata = f.core_metadata
            if not core_metadata and f.filename.endswith(".whl"):
                # uv only uses wheels with metadata. For wheels whose index
                # doesn't serve it, UvResolver reads it from the wheel.
                core_metadata = True
                without_metadata[f.url] = f.size
            files.append(
                {
                    "filename": f.filename,
                    "url": f.url,
                    "hashes": f.hashes,
                    "core-metadata": core_metadata or False,
                    "yanked": f.yanked,
                    "requires-python": f.requires_python,
                    "size": f.size,
                }
            )
        page_json = {
            "meta": {"api-version": "1.1"},
            "name": name,
            "versions": list(page.versions),
            "files": files,
        }
        return page_json, without_metadata
