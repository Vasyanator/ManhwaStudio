"""
File: modules/ai_backend/runtime/import_guard.py

Purpose:
Serializes every import of the self-replacing AI packages (`transformers`,
`diffusers`) and of the packages entangled with them, so a first import from two
IPC worker threads cannot hand one of them a stale module.

Main responsibilities:
- wrap `builtins.__import__` and `importlib.import_module` once per process;
- take one process-wide `threading.RLock` for an import whose absolute root is in
  `GUARDED_ROOTS`, including a relative import made from inside such a package;
- leave every other import to the original function, without the lock.

Key functions:
- `install()`

Why this exists:
`transformers/__init__.py` and `diffusers/__init__.py` replace their own
`sys.modules` entry at the very end of a slow init (seconds, minutes on a busy
disk). A thread that reached the import meanwhile already holds the ORIGINAL
module and is blocked on the module lock; when it wakes it continues with that
object, which has no lazy `__getattr__`, and fails with `cannot import name X`.
The lazy packages nested inside race the same way, so importing the top packages
early does not help (tested). The guard makes a second thread wait BEFORE it looks
in `sys.modules`.

Why both entry points are wrapped:
The libraries' lazy machinery reaches their own submodules through
`importlib.import_module` (`_LazyModule._get_module`, the `Auto*` mappings,
diffusers' pipeline loading), not through an import statement. That function
never passes through `builtins.__import__`. Left unwrapped it would be worse than
unguarded: a thread would take a module lock first and the guard second (from an
import statement in that module), while an import statement takes the guard first
and the module lock second, a deadlock CPython's module-lock detector cannot see.
`test_import_guard.py` pins this shape.

Limits:
- Reached only through these two functions. A module bound `from importlib import
  import_module` BEFORE `install()`, a direct `importlib._bootstrap` call and C code
  calling `PyImport_ImportModuleLevelObject` (Cython's `import`) bypass the guard.
- Lock order is guard -> module lock. It holds only if no package OUTSIDE
  `GUARDED_ROOTS` both is imported by a guarded root and imports one at module
  level. That is why `peft`, `accelerate` and `kornia` are guarded although they do
  not self-replace. Extend `GUARDED_ROOTS` when a dependency update adds such an edge.
- An import under the guard must not wait for a thread that imports a guarded root.
- A thread already holding a stale reference is not repaired. The guard prevents
  the reference from being taken, which requires `install()` before the first
  worker exists.

Notes:
Standard library only, so the entrypoint can install it before anything else. The
installed state lives on the `builtins` function, not in this module: the package
is reachable under two names (`ai_backend.*`, `modules.ai_backend.*`) and a second
copy of this file must still see that the guard is in place.
"""

from __future__ import annotations

import builtins
import functools
import importlib
import logging
import threading
from collections.abc import Callable, Collection, Mapping
from types import ModuleType
from typing import Any

log = logging.getLogger(__name__)

#: Packages whose imports run one at a time. `transformers` and `diffusers`
#: self-replace. The others are imported by those two and import a guarded root at
#: module level, so outside the guard they would invert the lock order: `peft`
#: imports `transformers`, `kornia/__init__.py` eagerly reaches
#: `from accelerate import Accelerator`, and the LaMa bundle imports `kornia` on a
#: worker while `diffusers` may import it under the guard.
GUARDED_ROOTS: frozenset[str] = frozenset({"transformers", "diffusers", "accelerate", "peft", "kornia"})

#: Set on the wrapper in `builtins`; see the module notes on why it is not a global.
_INSTALLED_MARKER = "_ms_import_guard"

#: The one lock. Reentrant: a guarded package's own imports nest inside the first.
_GUARD_LOCK = threading.RLock()


def _package_of(importer_globals: Mapping[str, Any] | None) -> str:
    """Return the package a relative import is resolved against, "" if unknown.

    Same precedence as `importlib._bootstrap._calc___package__`. Never raises: a
    malformed importer is left for the original import to reject.
    """
    if importer_globals is None:
        return ""
    package = importer_globals.get("__package__")
    if package is not None:
        return str(package)
    spec = importer_globals.get("__spec__")
    if spec is not None:
        return str(spec.parent)
    name = str(importer_globals.get("__name__", ""))
    return name if "__path__" in importer_globals else name.rpartition(".")[0]


def _import_root(name: object, importer_globals: Mapping[str, Any] | None, level: int) -> str:
    """Return the top-level package an `__import__` call targets.

    `name` and `level` are the `__import__` arguments. A non-string name yields ""
    so the original function raises its own `TypeError`.
    """
    if level > 0:
        return _package_of(importer_globals).partition(".")[0]
    return name.partition(".")[0] if isinstance(name, str) else ""


def _make_guarded_import(original: Callable[..., ModuleType], lock: Any, roots: Collection[str]) -> Callable[..., ModuleType]:
    """Return a `builtins.__import__` replacement around `original`.

    `lock` is a context manager taken only for a target in `roots`; the signature
    and the parameter names are the ones `__import__` documents.
    """

    @functools.wraps(original)
    def guarded_import(name: str, globals: Mapping[str, Any] | None = None, locals: Mapping[str, Any] | None = None, fromlist: Any = (), level: int = 0) -> ModuleType:  # noqa: A002 - documented `__import__` parameter names
        if _import_root(name, globals, level) in roots:
            with lock:
                return original(name, globals, locals, fromlist, level)
        return original(name, globals, locals, fromlist, level)

    return guarded_import


def _make_guarded_import_module(original: Callable[..., ModuleType], lock: Any, roots: Collection[str]) -> Callable[..., ModuleType]:
    """Return an `importlib.import_module` replacement around `original`.

    A relative `name` is resolved against `package`. A relative name without a
    package reaches `original`, which raises its own `TypeError`.
    """

    @functools.wraps(original)
    def guarded_import_module(name: str, package: str | None = None) -> ModuleType:
        target = (package or "") if name.startswith(".") else name
        if target.partition(".")[0] in roots:
            with lock:
                return original(name, package)
        return original(name, package)

    return guarded_import_module


def install(roots: Collection[str] = GUARDED_ROOTS) -> bool:
    """Install the guard for this process; return True if this call installed it.

    Must run before any thread that may import a guarded root exists. Idempotent
    across both import names of this module: a later call changes nothing, whatever
    `roots` it passes. There is no uninstall; tests exercise it in a subprocess.
    """
    if getattr(builtins.__import__, _INSTALLED_MARKER, False):
        return False
    guarded_import = _make_guarded_import(builtins.__import__, _GUARD_LOCK, roots)
    setattr(guarded_import, _INSTALLED_MARKER, True)
    guarded_import_module = _make_guarded_import_module(importlib.import_module, _GUARD_LOCK, roots)
    # The library modules call `importlib.import_module` by attribute, so replacing
    # the attribute reaches them; `importlib` itself stays untouched otherwise.
    importlib.import_module = guarded_import_module
    builtins.__import__ = guarded_import
    log.info("import guard installed: roots=%s", sorted(roots))
    return True
