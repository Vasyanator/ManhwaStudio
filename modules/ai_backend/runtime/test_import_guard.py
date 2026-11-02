"""
File: modules/ai_backend/runtime/test_import_guard.py

Purpose:
Pins `runtime/import_guard.py`: root resolution, the lock's reach, idempotent
installation, the two race shapes it exists for, and its place in the entrypoint.

Main responsibilities:
- unit cases on the wrapper factories with a spy lock (nothing is installed here);
- subprocess cases, so `builtins` of the test process stays untouched, over a
  self-replacing fake package written to a temporary directory;
- one case on the real `transformers`, skipped when it is absent or too slow.

Notes:
The race cases use no timing. A thread waits until `sys._current_frames` or
`importlib._bootstrap._blocking_on` shows the other thread parked where the case
needs it, so the unguarded controls fail on every run instead of sometimes. Python
3.11 internals are read only inside the child scripts; a Python that changes them
fails the control, which is the moment to re-check that the guard is still needed.
"""

from __future__ import annotations

import ast
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
from collections.abc import Iterator
from pathlib import Path
from types import ModuleType, SimpleNamespace
from typing import Any

import pytest

from .import_guard import GUARDED_ROOTS, _import_root, _make_guarded_import, _make_guarded_import_module
from .paths import program_root

#: Upper bound of one fake-package child. It only ends a broken run: a healthy one
#: takes well under a second, and a deadlock is reported by the child itself.
_CHILD_TIMEOUT_SECS = 60

#: Budget of the real-`transformers` case. A cold disk can need minutes, which says
#: nothing about the guard, so running out of it skips.
_REAL_IMPORT_BUDGET_SECS = 60

_LAZY_PACKAGE_INIT = '''
import importlib, sys, types
import _guard_sync

_guard_sync.in_init(__name__)
_LAZY = {lazy}

class _Lazy(types.ModuleType):
    def __getattr__(self, attr):
        if attr in _LAZY:
            value = getattr(importlib.import_module("." + _LAZY[attr], __name__), attr)
            setattr(self, attr, value)
            return value
        raise AttributeError(f"module {{__name__!r}} has no attribute {{attr!r}}")

_replacement = _Lazy(__name__)
_replacement.__dict__.update(__path__=__path__, __spec__=__spec__, __file__=__file__, __package__=__package__)
sys.modules[__name__] = _replacement
'''

#: Everything the child scripts share: paths, the guard switch and the sync seam
#: that the fake package imports as `_guard_sync`.
_CHILD_PRELUDE = '''
import importlib, json, os, sys, threading, time, types
from importlib import _bootstrap

repo, base, guard = sys.argv[1], sys.argv[2], sys.argv[3]
sys.path[:0] = [base, repo]
original_import_module = importlib.import_module
if guard != "off":
    from modules.ai_backend.runtime import import_guard
    assert import_guard.install(frozenset({"fakeswap"}))
if guard == "statements-only":
    importlib.import_module = original_import_module

sync = types.ModuleType("_guard_sync")
sync.in_init = lambda name: None
sync.in_submodule = lambda: None
sys.modules["_guard_sync"] = sync
DEADLINE_SECS = 30

def wait_until_parked(tid):
    """Spin until thread `tid` blocks where this run expects it."""
    deadline = time.monotonic() + DEADLINE_SECS
    while time.monotonic() < deadline:
        if guard == "on":
            frame = sys._current_frames().get(tid)
            if frame is not None and frame.f_code.co_name in ("guarded_import", "guarded_import_module"):
                return
        elif tid in _bootstrap._blocking_on:
            return
        time.sleep(0.001)
    print(json.dumps({"barrier": "timed out"}), flush=True)
    os._exit(4)

def capture(results, key, body):
    try:
        body()
        results[key] = "ok"
    except BaseException as exc:
        results[key] = f"{type(exc).__name__}: {exc}"

def finish(results, threads, join_secs=DEADLINE_SECS):
    for thread in threads:
        thread.join(join_secs)
    results["hung"] = sum(thread.is_alive() for thread in threads)
    print(json.dumps(results), flush=True)
    os._exit(0)
'''

#: T2 arrives while T1 runs the slow init, the incident's shape.
_STALE_MODULE_CHILD = _CHILD_PRELUDE + '''
results = {}
in_init = threading.Event()
idents = {}

def on_init(name):
    in_init.set()
    in_init_second = idents["second"]
    wait_until_parked(in_init_second)
sync.in_init = on_init

def first():
    from fakeswap import Alpha

def second():
    in_init.wait(DEADLINE_SECS)
    from fakeswap import Alpha

t2 = threading.Thread(target=capture, args=(results, "second", second), daemon=True)
t2.start()
idents["second"] = t2.ident
t1 = threading.Thread(target=capture, args=(results, "first", first), daemon=True)
t1.start()
finish(results, [t1, t2])
'''

#: A lazy path through `importlib.import_module` meets an import statement. A holds
#: the module lock of `fakeswap.slow_sub` and needs a statement of its own; B is a
#: statement that needs that module.
_LAZY_PATH_CHILD = _CHILD_PRELUDE + '''
import fakeswap
results = {}
in_sub = threading.Event()
idents = {}

def on_submodule():
    in_sub.set()
    wait_until_parked(idents["statement"])
sync.in_submodule = on_submodule

def statement():
    in_sub.wait(DEADLINE_SECS)
    from fakeswap import slow_sub

b = threading.Thread(target=capture, args=(results, "statement", statement), daemon=True)
b.start()
idents["statement"] = b.ident
a = threading.Thread(target=capture, args=(results, "lazy", lambda: importlib.import_module("fakeswap.slow_sub")), daemon=True)
a.start()
# The control is expected to hang, so it gets no long wait.
finish(results, [a, b], 1 if guard == "statements-only" else DEADLINE_SECS)
'''

#: Every import shape at once on a fresh package, many rounds in one process.
_STRESS_CHILD = _CHILD_PRELUDE + '''
sync.in_init = lambda name: time.sleep(0.002)
ROUNDS, WORKERS = 40, 8

def statement():
    from fakeswap import Alpha

def nested():
    from fakeswap.nested import Gamma

def deep():
    importlib.import_module("fakeswap.nested.deep")

def attribute():
    import fakeswap
    fakeswap.Alpha

def relative():
    importlib.import_module(".nested", "fakeswap").Gamma

SHAPES = [statement, nested, deep, attribute, relative, statement, nested, attribute]
failures = []
for _ in range(ROUNDS):
    for key in [k for k in sys.modules if k == "fakeswap" or k.startswith("fakeswap.")]:
        del sys.modules[key]
    start = threading.Barrier(WORKERS)
    results = {}

    def run(index):
        start.wait()
        capture(results, index, SHAPES[index])

    threads = [threading.Thread(target=run, args=(index,), daemon=True) for index in range(WORKERS)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(DEADLINE_SECS)
    if any(thread.is_alive() for thread in threads):
        print(json.dumps({"hung": True, "failures": failures}), flush=True)
        os._exit(3)
    failures += [value for value in results.values() if value != "ok"]
print(json.dumps({"hung": False, "failures": failures}), flush=True)
os._exit(0)
'''

_IDEMPOTENT_CHILD = '''
import builtins, importlib, json, sys
repo = sys.argv[1]
sys.path[:0] = [repo + "/modules", repo]
before = builtins.__import__, importlib.import_module
from modules.ai_backend.runtime import import_guard as first_name
installed = [first_name.install()]
after = builtins.__import__, importlib.import_module
installed.append(first_name.install())
# The same file under the entrypoint's import root: a second copy of the module.
from ai_backend.runtime import import_guard as second_name
installed.append(second_name.install())
print(json.dumps({
    "two_copies": first_name is not second_name,
    "installed": installed,
    "replaced": [after[0] is not before[0], after[1] is not before[1]],
    "stable": [builtins.__import__ is after[0], importlib.import_module is after[1]],
}))
'''

_REAL_TRANSFORMERS_CHILD = '''
import faulthandler, importlib, json, os, sys, threading
faulthandler.dump_traceback_later(int(sys.argv[2]), exit=True)
sys.path.insert(0, sys.argv[1])
from modules.ai_backend.runtime import import_guard
assert import_guard.install()

def statement():
    from transformers import Qwen3Config, Qwen3Model

def config_only():
    from transformers import Qwen3Config

def lazy_path():
    importlib.import_module("transformers.models.qwen3.modeling_qwen3")

shapes = [statement, config_only, lazy_path]
start = threading.Barrier(len(shapes))
results = {}

def run(body):
    start.wait()
    try:
        body()
        results[body.__name__] = "ok"
    except BaseException as exc:
        results[body.__name__] = f"{type(exc).__name__}: {exc}"

threads = [threading.Thread(target=run, args=(body,), daemon=True) for body in shapes]
for thread in threads:
    thread.start()
for thread in threads:
    thread.join()
print(json.dumps(results), flush=True)
os._exit(0)
'''


class _SpyLock:
    """A context manager that counts how often it was taken."""

    def __init__(self) -> None:
        self.entries = 0

    def __enter__(self) -> None:
        self.entries += 1

    def __exit__(self, *_exc: object) -> None:
        return None


def _write_lazy_package(directory: Path, lazy: dict[str, str]) -> None:
    """Write a package at `directory` that replaces itself with a lazy module."""
    directory.mkdir(parents=True)
    (directory / "__init__.py").write_text(_LAZY_PACKAGE_INIT.format(lazy=repr(lazy)), encoding="utf-8")


@pytest.fixture
def fake_base() -> Iterator[Path]:
    """Yield a temporary directory holding the self-replacing package `fakeswap`."""
    with tempfile.TemporaryDirectory(prefix="ms-import-guard-") as base:
        root = Path(base) / "fakeswap"
        _write_lazy_package(root, {"Alpha": "impl"})
        (root / "impl.py").write_text("Alpha = object()\n", encoding="utf-8")
        (root / "slow_sub.py").write_text("import _guard_sync\n_guard_sync.in_submodule()\nfrom .impl import Alpha\n", encoding="utf-8")
        _write_lazy_package(root / "nested", {"Gamma": "deep"})
        (root / "nested" / "deep.py").write_text("from ..impl import Alpha as Gamma\n", encoding="utf-8")
        yield Path(base)


def _run_child(script: str, *arguments: str, timeout: int = _CHILD_TIMEOUT_SECS) -> dict[str, Any]:
    """Run `script` in a fresh interpreter and return the JSON of its last line."""
    environment = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1", "HF_HUB_OFFLINE": "1", "TRANSFORMERS_OFFLINE": "1"}
    completed = subprocess.run(
        [sys.executable, "-c", script, str(program_root()), *arguments],
        capture_output=True,
        text=True,
        timeout=timeout,
        env=environment,
        check=False,
    )
    assert completed.returncode == 0, completed.stderr[-2000:]
    return json.loads(completed.stdout.strip().splitlines()[-1])


# -- root resolution ------------------------------------------------------------


@pytest.mark.parametrize(
    ("name", "importer_globals", "level", "expected"),
    [
        ("transformers", None, 0, "transformers"),
        ("transformers.models.auto", None, 0, "transformers"),
        ("json", {"__package__": "transformers.models"}, 0, "json"),
        ("utils", {"__package__": "diffusers.loaders"}, 1, "diffusers"),
        ("", {"__package__": "peft.tuners.lora"}, 2, "peft"),
        ("x", {"__package__": "ai_backend.ipc"}, 1, "ai_backend"),
        ("x", {"__package__": None, "__spec__": SimpleNamespace(parent="accelerate.utils")}, 1, "accelerate"),
        ("x", {"__name__": "transformers.utils.hub"}, 1, "transformers"),
        ("x", {"__name__": "transformers.utils", "__path__": []}, 1, "transformers"),
        ("x", {}, 1, ""),
        ("x", None, 1, ""),
        (b"bytes", None, 0, ""),
    ],
)
def test_import_root_resolves_the_absolute_top_package(name: Any, importer_globals: Any, level: int, expected: str) -> None:
    assert _import_root(name, importer_globals, level) == expected


def test_the_roots_include_every_package_of_the_lock_order_rule() -> None:
    assert GUARDED_ROOTS == {"transformers", "diffusers", "accelerate", "peft", "kornia"}


# -- the lock's reach -----------------------------------------------------------


@pytest.mark.parametrize(
    ("name", "importer_globals", "level", "locked"),
    [
        ("transformers", None, 0, True),
        ("diffusers.utils", None, 0, True),
        ("generation", {"__package__": "transformers"}, 1, True),
        ("json", None, 0, False),
        ("transformers_stream_generator", None, 0, False),
        ("framing", {"__package__": "ai_backend.ipc"}, 1, False),
    ],
)
def test_import_statements_take_the_lock_only_for_a_guarded_root(name: str, importer_globals: Any, level: int, locked: bool) -> None:
    calls: list[tuple[Any, ...]] = []
    module = ModuleType("result")

    def original(*arguments: Any) -> ModuleType:
        calls.append(arguments)
        return module

    lock = _SpyLock()
    guarded = _make_guarded_import(original, lock, GUARDED_ROOTS)
    assert guarded(name, importer_globals, None, ("Name",), level) is module
    assert calls == [(name, importer_globals, None, ("Name",), level)]
    assert lock.entries == (1 if locked else 0)


@pytest.mark.parametrize(
    ("name", "package", "locked"),
    [
        ("diffusers", None, True),
        ("transformers.models.qwen3", None, True),
        (".qwen3", "transformers.models", True),
        ("..impl", "peft.tuners.lora", True),
        ("numpy", None, False),
        (".framing", "ai_backend.ipc", False),
        (".orphan", None, False),
    ],
)
def test_import_module_takes_the_lock_only_for_a_guarded_root(name: str, package: str | None, locked: bool) -> None:
    calls: list[tuple[Any, ...]] = []
    module = ModuleType("result")

    def original(*arguments: Any) -> ModuleType:
        calls.append(arguments)
        return module

    lock = _SpyLock()
    guarded = _make_guarded_import_module(original, lock, GUARDED_ROOTS)
    assert guarded(name, package) is module
    assert calls == [(name, package)]
    assert lock.entries == (1 if locked else 0)


def test_a_failed_import_releases_the_lock_and_keeps_the_error() -> None:
    def original(*_arguments: Any) -> ModuleType:
        raise ImportError("refused")

    guarded = _make_guarded_import(original, _SpyLock(), GUARDED_ROOTS)
    with pytest.raises(ImportError, match="refused"):
        guarded("transformers")


def test_install_is_idempotent_across_both_import_names() -> None:
    report = _run_child(_IDEMPOTENT_CHILD)
    assert report == {
        "two_copies": True,
        "installed": [True, False, False],
        "replaced": [True, True],
        "stable": [True, True],
    }


# -- the races ------------------------------------------------------------------


def test_control_without_the_guard_a_waiter_keeps_the_stale_module(fake_base: Path) -> None:
    # This pins the library defect itself: if it ever stops failing, Python or the
    # package changed and the guard may no longer be needed.
    report = _run_child(_STALE_MODULE_CHILD, str(fake_base), "off")
    assert report["first"] == "ok"
    assert report["second"].startswith("ImportError: cannot import name 'Alpha' from 'fakeswap'")
    assert report["hung"] == 0


def test_with_the_guard_a_waiter_gets_the_replaced_module(fake_base: Path) -> None:
    report = _run_child(_STALE_MODULE_CHILD, str(fake_base), "on")
    assert report == {"first": "ok", "second": "ok", "hung": 0}


def test_control_guarding_only_statements_deadlocks_against_a_lazy_path(fake_base: Path) -> None:
    # This is why `importlib.import_module` is wrapped too.
    report = _run_child(_LAZY_PATH_CHILD, str(fake_base), "statements-only")
    assert report["hung"] == 2


def test_with_both_entry_points_guarded_a_lazy_path_cannot_deadlock(fake_base: Path) -> None:
    report = _run_child(_LAZY_PATH_CHILD, str(fake_base), "on")
    assert report == {"lazy": "ok", "statement": "ok", "hung": 0}


def test_every_import_shape_at_once_stays_clean_under_the_guard(fake_base: Path) -> None:
    report = _run_child(_STRESS_CHILD, str(fake_base), "on")
    assert report == {"hung": False, "failures": []}


def test_real_transformers_first_import_from_three_threads() -> None:
    spec = importlib.util.find_spec("transformers")
    if spec is None or spec.origin is None or importlib.util.find_spec("torch") is None:
        pytest.skip("transformers or torch is not installed")
    if not (Path(spec.origin).parent / "models" / "qwen3").is_dir():
        pytest.skip("this transformers has no Qwen3 model")
    try:
        report = _run_child(_REAL_TRANSFORMERS_CHILD, str(_REAL_IMPORT_BUDGET_SECS - 5), timeout=_REAL_IMPORT_BUDGET_SECS)
    except subprocess.TimeoutExpired:
        pytest.skip(f"the import did not finish in {_REAL_IMPORT_BUDGET_SECS} s (cold disk)")
    assert report == {"statement": "ok", "config_only": "ok", "lazy_path": "ok"}


# -- the entrypoint -------------------------------------------------------------


def test_the_entrypoint_installs_the_guard_before_it_imports_the_backend() -> None:
    tree = ast.parse((program_root() / "ai_backend.py").read_text(encoding="utf-8"))
    main = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == "main")
    install = next(
        statement.lineno
        for statement in main.body
        if isinstance(statement, ast.Expr)
        and isinstance(statement.value, ast.Call)
        and isinstance(statement.value.func, ast.Attribute)
        and statement.value.func.attr == "install"
    )
    other_imports = [
        statement.lineno
        for statement in main.body
        if isinstance(statement, ast.ImportFrom) and statement.names[0].name != "import_guard"
    ]
    assert other_imports, "the entrypoint no longer imports the backend inside main()"
    assert install < min(other_imports)
