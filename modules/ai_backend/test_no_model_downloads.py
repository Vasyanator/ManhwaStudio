"""
File: modules/ai_backend/test_no_model_downloads.py

Purpose:
The one guard of "the backend downloads nothing": a static scan of the model domains and the
offline fence of the repo-root `ai_backend.py`. A forgotten download then fails here, or at run
time on the fence, instead of reaching the network.

Main responsibilities:
- scan every file of the scanned directories (and the handlers of the domains whose downloads
  moved to Rust) for network clients and Hugging Face download calls, against `_ALLOWED`;
- pin the fence: assigned, complete, above everything that could import a third-party package;
- prove the fence beats a hostile shell value in a real interpreter;
- keep the deleted download engine deleted.

Notes:
- Everything is read from the syntax tree, so a mention in a comment or a string does not trip
  the scan and a function-local import does. Nothing scanned is executed.
"""

from __future__ import annotations

import ast
import os
import subprocess
import sys
from pathlib import Path

import pytest

from modules.ai_backend.runtime.paths import program_root

BACKEND_ROOT = Path(__file__).resolve().parent
ENTRYPOINT = program_root() / "ai_backend.py"

#: Modules that reach the network: the module itself and everything below it.
_FORBIDDEN_MODULES = ("requests", "huggingface_hub", "urllib.request", "httpx", "aiohttp")

#: Hub download entry points, also caught when reached through a re-export or a module attribute.
_FORBIDDEN_NAMES = frozenset({"HfApi", "hf_hub_download", "snapshot_download"})

#: Directories scanned recursively: every model domain and the layers under them.
_SCANNED_DIRS = ("ocr", "detection", "inpaint", "watermark", "reline", "engines", "runtime")

#: Handlers of the domains whose downloads moved to Rust; `ipc/` is otherwise model-free.
_SCANNED_FILES = (
    BACKEND_ROOT / "ipc" / "handlers" / "flux_fill.py",
    BACKEND_ROOT / "ipc" / "handlers" / "inpaint.py",
    BACKEND_ROOT / "ipc" / "handlers" / "watermark.py",
    BACKEND_ROOT / "ipc" / "handlers" / "reline.py",
)

#: Accepted hits: file (relative to the package) -> exactly the references allowed there and why.
#: An entry that no longer matches its file fails `test_every_allowlist_entry_is_still_needed`.
_ALLOWED: dict[str, tuple[frozenset[str], str]] = {
    "detection/textdetector/yolov5/common.py": (
        frozenset({"requests"}),
        "vendored upstream YOLOv5 file; the import is unused and the vendored tree keeps its upstream contents",
    ),
    "inpaint/test_lama_mpe.py": (
        frozenset({"requests", "urllib.request"}),
        "test only: it imports both to replace their entry points with a function that fails the test",
    ),
    "inpaint/test_sdxl.py": (
        frozenset({"hf_hub_download", "snapshot_download"}),
        "test only: it fills a fake `huggingface_hub` module with functions that fail the test",
    ),
}

#: The fence `ai_backend.py` must assign, as `os.environ[name] = value`.
_FENCE = {"HF_HUB_OFFLINE": "1", "TRANSFORMERS_OFFLINE": "1", "HF_HUB_DISABLE_TELEMETRY": "1"}


def _is_forbidden_module(module: str) -> bool:
    return any(module == name or module.startswith(f"{name}.") for name in _FORBIDDEN_MODULES)


def _network_references(source: str) -> set[str]:
    """Every forbidden module or name `source` references, at any nesting level."""
    found: set[str] = set()
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.Import):
            found.update(alias.name for alias in node.names if _is_forbidden_module(alias.name))
        elif isinstance(node, ast.ImportFrom):
            if node.level == 0 and node.module is not None:
                # `from urllib import request` names the forbidden module only through the alias.
                dotted = (f"{node.module}.{alias.name}" for alias in node.names)
                found.update([node.module] if _is_forbidden_module(node.module) else filter(_is_forbidden_module, dotted))
            found.update(alias.name for alias in node.names if alias.name in _FORBIDDEN_NAMES)
        elif isinstance(node, ast.Name) and node.id in _FORBIDDEN_NAMES:
            found.add(node.id)
        elif isinstance(node, ast.Attribute):
            if node.attr in _FORBIDDEN_NAMES:
                found.add(node.attr)
            elif node.attr == "request" and isinstance(node.value, ast.Name) and node.value.id == "urllib":
                found.add("urllib.request")
    return found


def _scanned_files() -> list[Path]:
    files = [path for directory in _SCANNED_DIRS for path in sorted((BACKEND_ROOT / directory).rglob("*.py"))]
    return [*files, *_SCANNED_FILES]


def _references_by_file() -> dict[str, set[str]]:
    """Forbidden references per scanned file (relative POSIX path); files without any are left out."""
    references = {path.relative_to(BACKEND_ROOT).as_posix(): _network_references(path.read_text(encoding="utf-8")) for path in _scanned_files()}
    return {name: found for name, found in references.items() if found}


def _fence_assignment(statement: ast.stmt) -> tuple[str, object] | None:
    """`(name, value)` when `statement` is `os.environ["<name>"] = <constant>`, else `None`."""
    if not isinstance(statement, ast.Assign) or len(statement.targets) != 1:
        return None
    target = statement.targets[0]
    if not isinstance(target, ast.Subscript) or ast.unparse(target.value) != "os.environ":
        return None
    if not isinstance(target.slice, ast.Constant) or not isinstance(statement.value, ast.Constant):
        return None
    return str(target.slice.value), statement.value.value


def _is_standard_library_import(statement: ast.stmt) -> bool:
    if isinstance(statement, ast.Import):
        return all(alias.name.partition(".")[0] in sys.stdlib_module_names for alias in statement.names)
    if isinstance(statement, ast.ImportFrom):
        return statement.level == 0 and (statement.module or "").partition(".")[0] in sys.stdlib_module_names
    return False


def _fence_violations(source: str) -> list[str]:
    """Why `source` does not fence the process; empty when it does.

    The fence is module-level assignments, so it runs before any function body and therefore before
    the third-party imports inside `main()`. Above its last line only the docstring and standard
    library imports may stand: nothing that could import `huggingface_hub` or run code that does.
    """
    body = ast.parse(source).body
    assigned = {found[0]: (index, found[1]) for index, statement in enumerate(body) if (found := _fence_assignment(statement)) is not None}

    violations = [f"{name}: not assigned at module level" for name in _FENCE if name not in assigned]
    violations.extend(f"{name}: assigned {assigned[name][1]!r}" for name, value in _FENCE.items() if name in assigned and assigned[name][1] != value)
    if violations:
        return violations

    end = max(assigned[name][0] for name in _FENCE)
    for index, statement in enumerate(body[:end]):
        is_docstring = index == 0 and isinstance(statement, ast.Expr) and isinstance(statement.value, ast.Constant)
        if not (is_docstring or _is_standard_library_import(statement) or _fence_assignment(statement) is not None):
            violations.append(f"line {statement.lineno}: {ast.unparse(statement).splitlines()[0]}")
    return violations


def test_no_scanned_file_references_a_network_client_outside_the_allowlist() -> None:
    allowed = {name: entry[0] for name, entry in _ALLOWED.items()}
    unexpected = {name: sorted(found - allowed.get(name, frozenset())) for name, found in _references_by_file().items() if found - allowed.get(name, frozenset())}

    assert unexpected == {}


def test_every_allowlist_entry_is_still_needed() -> None:
    references = _references_by_file()

    assert {name: sorted(entry[0] - references.get(name, set())) for name, entry in _ALLOWED.items() if entry[0] - references.get(name, set())} == {}


def test_every_explicitly_scanned_file_exists() -> None:
    assert [path for path in _SCANNED_FILES if not path.is_file()] == []


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        ("def fetch():\n    from huggingface_hub import hf_hub_download\n    import requests\n", {"huggingface_hub", "hf_hub_download", "requests"}),
        ("import huggingface_hub.file_download\n", {"huggingface_hub.file_download"}),
        ("from urllib import request\n", {"urllib.request"}),
        ("import urllib\nurllib.request.urlopen('u')\n", {"urllib.request"}),
        ("from urllib.request import urlopen\n", {"urllib.request"}),
        ("from transformers.utils.hub import snapshot_download\n", {"snapshot_download"}),
        ("from . import hf_hub_download\n", {"hf_hub_download"}),
        ("api = hub.HfApi()\n", {"HfApi"}),
        ("# import requests\ntext = 'hf_hub_download'\n", set()),
        ("from urllib.parse import quote\n", set()),
        ("from .requests import x\n", set()),
    ],
    ids=["local", "submodule", "from-urllib", "attribute", "from-request", "reexport", "relative", "api", "comment", "urllib-parse", "own-module"],
)
def test_the_scan_reads_the_syntax_tree(source: str, expected: set[str]) -> None:
    assert _network_references(source) == expected


def test_the_fence_sits_above_every_third_party_import() -> None:
    assert _fence_violations(ENTRYPOINT.read_text(encoding="utf-8")) == []


_OFFLINE, _TRANSFORMERS, _TELEMETRY = (f'os.environ["{name}"] = "1"\n' for name in _FENCE)
_GOOD_FENCE = _OFFLINE + _TRANSFORMERS + _TELEMETRY
_INDENTED_FENCE = f"    {_OFFLINE}    {_TRANSFORMERS}    {_TELEMETRY}"


@pytest.mark.parametrize(
    ("source", "expected"),
    [
        ('"""Doc."""\nfrom __future__ import annotations\nimport os\n' + _GOOD_FENCE + "import torch\n", []),
        ("import os\nimport transformers\n" + _GOOD_FENCE, ["line 2: import transformers"]),
        ("import os\nimport config\n" + _GOOD_FENCE, ["line 2: import config"]),
        ("import os\nsetup()\n" + _GOOD_FENCE, ["line 2: setup()"]),
        ('import os\nos.environ.setdefault("HF_HUB_OFFLINE", "1")\n' + _TRANSFORMERS + _TELEMETRY, ["HF_HUB_OFFLINE: not assigned at module level"]),
        ("import os\n" + _OFFLINE + 'os.environ["TRANSFORMERS_OFFLINE"] = "0"\n' + _TELEMETRY, ["TRANSFORMERS_OFFLINE: assigned '0'"]),
        ("import os\ndef main():\n" + _INDENTED_FENCE, [f"{name}: not assigned at module level" for name in _FENCE]),
    ],
    ids=["good", "third-party-above", "project-module-above", "call-above", "setdefault", "wrong-value", "inside-a-function"],
)
def test_the_fence_check_tells_a_good_fence_from_a_bad_one(source: str, expected: list[str]) -> None:
    assert _fence_violations(source) == expected


def test_the_fence_beats_a_hostile_shell_value(tmp_path: Path) -> None:
    pytest.importorskip("huggingface_hub")
    probe = (
        "import os, runpy, sys\n"
        "runpy.run_path(sys.argv[1], run_name='fence_probe')\n"
        "import huggingface_hub.constants as constants\n"
        "print(constants.HF_HUB_OFFLINE, constants.HF_HUB_DISABLE_TELEMETRY, *(os.environ[name] for name in sys.argv[2:]))\n"
    )
    hostile = {**os.environ, **dict.fromkeys(_FENCE, "0")}

    # `-c` puts the working directory on `sys.path`, hence the empty one: only the entrypoint runs.
    completed = subprocess.run([sys.executable, "-c", probe, str(ENTRYPOINT), *_FENCE], env=hostile, cwd=tmp_path, capture_output=True, text=True, timeout=120, check=False)

    assert completed.returncode == 0, completed.stderr
    assert completed.stdout.split() == ["True", "True", *_FENCE.values()]


def test_the_download_engine_stays_deleted() -> None:
    assert not (BACKEND_ROOT / "engines" / "model_download.py").exists()
