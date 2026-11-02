"""
File: modules/ai_backend/watermark/code_fetch.py

Purpose:
Verification and import of the three upstream watermark-removal networks (SLBR,
WDNet, SplitNet). None of the three repositories carries a LICENSE file, so their
source is NEVER vendored into ManhwaStudio. The application downloads it onto the
user's machine (Rust: `ms_sysprobe::ai_models`) into `<model_dir>/src/`, and this
module hashes it and imports it without ever modifying it. It reaches no network.

Main responsibilities:
- read and validate `code_manifest.json`, the one pin table (commit SHA + per-file
  size and SHA-256 of the ten files that make up the three closures) shared with
  the Rust downloader, refusing any entry that could not be a pin;
- refuse a run whose code checkout is missing or does not match the manifest
  (`require_model_code`);
- import the files without touching `sys.path` and without ever handing a path to
  the import system: every file's bytes are read ONCE, hashed, and executed from
  memory, under pinned-`__path__` package stubs for SLBR (`src.*`) and SplitNet
  (`scripts.*`) plus `types.ModuleType` stubs for the training-only imports;
- construct an untrained `torch.nn.Module` per model with the exact constructor
  arguments the released checkpoints were saved with.

Key functions:
- `code_root()`, `require_model_code()`
- `build_network()`, `input_size_multiple()`, `requires_square_input()`

Notes:
- The upstream `__init__.py` files are deliberately absent from the manifest.
  `src/__init__.py` and `src/utils/__init__.py` pull `progress.bar`,
  `tensorboardX`, `pytorch_ssim`, `pytorch_iou`, `scipy.misc.imread` and
  `skimage.measure.compare_psnr`, none of which exist in this project's
  environment. The pinned-`__path__` stubs replace them.
- A pinned `__path__` is not cosmetic: this repository's own root contains a
  directory named `src/` (the Rust tree), which implicit-namespace resolution
  would happily merge into the `src` package.
- Downloaded code is executed. The SHA-256 check is therefore a hard failure,
  not a warning, the manifest's commits must never be branch names, and a
  manifest entry that is not a well-formed pin is refused as a whole. The
  guarantee that matters is the LOAD-time one: verification and execution
  operate on the same in-memory bytes (`_read_verified_source`), so a file
  swapped between the two cannot slip through.
- The loader leaves `sys.modules` exactly as it found it: names as generic as
  `src`, `scripts`, `unet_parts`, `vgg` or `dataloader` are shadowed only for
  the duration of the import and every pre-existing entry is restored.
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import logging
import re
import sys
import threading
import types
from dataclasses import dataclass
from pathlib import Path
from typing import Any

log = logging.getLogger(__name__)

#: Catalog order. `MODEL_IDS[0]` is the default model everywhere in this domain.
MODEL_IDS: tuple[str, ...] = ("slbr", "wdnet", "splitnet")

#: The pin table, shared with Rust (which embeds this same file). It is read from
#: next to this module, so it moves with the package.
_MANIFEST_PATH = Path(__file__).resolve().with_name("code_manifest.json")

#: A full commit SHA: a branch name would silently change what the user executes.
_COMMIT_RE = re.compile(r"[0-9a-f]{40}")
#: A lowercase hex SHA-256 digest.
_SHA256_RE = re.compile(r"[0-9a-f]{64}")


@dataclass(frozen=True)
class _RemoteFile:
    """One upstream source file, pinned by size and SHA-256.

    `path` is relative to the repository root and is reproduced verbatim under
    `code_root(model_dir)`, because the files use package-absolute imports
    (`from src.networks.blocks import ...`) that a flat dump cannot satisfy.

    `module` is the `sys.modules` name the file is executed as. The loader never
    hands a path to the import system; it compiles and executes the exact bytes
    it hashed, which is what keeps verification and execution from diverging.
    """

    path: str
    size: int
    sha256: str
    module: str


@dataclass(frozen=True)
class _RepoSpec:
    """An upstream repository pinned to one commit, plus the files of its closure.

    `commit` is always a full 40-hex commit SHA: a branch name would silently
    change what the user executes.

    `files` is in DEPENDENCY ORDER and the loader executes it in that order, so
    every `from <sibling> import ...` inside a closure resolves out of
    `sys.modules` and never reopens a file.
    """

    owner: str
    repo: str
    commit: str
    files: tuple[_RemoteFile, ...]


#: Module (from the manifest) that defines each model's network class.
_NETWORK_MODULE: dict[str, str] = {
    "slbr": "src.networks.resunet",
    "wdnet": "ms_watermark_wdnet_net",
    "splitnet": "scripts.models.sa_resunet",
}

# Package directories that must exist as pinned-`__path__` stubs before the
# closure is imported, mapped model id -> ((package fullname, subdir), ...).
# The subdir is relative to `code_root(model_dir)`.
_PACKAGE_STUBS: dict[str, tuple[tuple[str, str], ...]] = {
    "slbr": (
        ("src", "src"),
        ("src.networks", "src/networks"),
        ("src.utils", "src/utils"),
    ),
    "splitnet": (
        ("scripts", "scripts"),
        ("scripts.models", "scripts/models"),
        ("scripts.utils", "scripts/utils"),
    ),
    "wdnet": (),
}

# Training-only modules faked in `sys.modules` before the import, never patched
# into the downloaded source: model id -> ((module fullname, attribute), ...).
# Every attribute may be `None` - none is referenced on the construction or the
# forward path.
_MODULE_STUBS: dict[str, tuple[tuple[str, str], ...]] = {
    # WDNet.py:5,7,8 - the real modules read the CLWD dataset, require
    # tensorboardX (absent from this environment) and download ImageNet VGG16.
    "wdnet": (
        ("dataloader", "dataloader"),
        ("tensorboardX", "SummaryWriter"),
        ("vgg", "Vgg16"),
    ),
    # blocks.py:11 and rasc.py:11 - perceptual loss only.
    "splitnet": (("scripts.models.vgg", "Vgg16"),),
    "slbr": (),
}

# Top-level `sys.modules` names this loader owns while a model is imported. A
# name is owned when it equals a root or is a dotted child of one, which is what
# `_restore_owned_namespace` uses to put `sys.modules` back exactly as it found
# it once the import is done.
#
# Every one of these names is generic enough to collide with something else in a
# long-lived backend process (`src` in particular: this repository's own root is
# on `sys.path` once LaMa V2 has been used, and it contains the Rust `src/`
# tree). Nothing the closures need survives in `sys.modules` afterwards: their
# imports are all module-level, so the bound names live in the module globals we
# keep in `_loaded_modules`.
_OWNED_NAMESPACES: dict[str, tuple[str, ...]] = {
    "slbr": ("src",),
    "wdnet": ("unet_parts", "ms_watermark_wdnet_net", "dataloader", "tensorboardX", "vgg"),
    "splitnet": ("scripts",),
}

# Input-size contract, measured upstream across 128-384: SLBR and SplitNet fail
# with "Sizes of tensors must match except in dimension 1" unless every spatial
# size is a multiple of 16; WDNet accepts anything, including odd sizes.
_SIZE_MULTIPLE: dict[str, int] = {"slbr": 16, "wdnet": 1, "splitnet": 16}

# SLBR swaps H and W in three `F.interpolate(..., size=x.shape[2:][::-1])` calls
# (blocks.py:430,432; resunet.py:243), so it rejects non-square input while
# refinement is on. We pad to a square instead of editing someone else's file.
_REQUIRES_SQUARE: dict[str, bool] = {"slbr": True, "wdnet": False, "splitnet": False}

# Guards the manifest read and the import; both are process-wide state.
_lock = threading.RLock()

# The validated manifest, read once per process; `None` until the first read. A
# refused manifest is not cached, so the next run reads it again.
_repos_cache: dict[str, _RepoSpec] | None = None

# model id -> the imported module object that owns the network class.
_loaded_modules: dict[str, types.ModuleType] = {}


def parse_manifest(text: str) -> dict[str, _RepoSpec]:
    """Parse and validate the text of `code_manifest.json`.

    The manifest decides which bytes get executed, so anything that could not be
    a pin refuses the WHOLE manifest rather than one entry: a model set other than
    `MODEL_IDS`, a commit that is not 40 lowercase hex characters, a digest that is
    not 64, a non-positive size, a path that could leave the checkout, or a module
    name outside the model's owned namespace (it would survive the import in
    `sys.modules`). A key neither side knows is refused too, as Rust refuses it.

    # Raises
    `ValueError` naming the offending entry.
    """
    try:
        raw = json.loads(text)
    except ValueError as exc:
        raise ValueError(f"not valid JSON: {exc}") from exc
    if not isinstance(raw, dict) or set(raw) != set(MODEL_IDS):
        keys = sorted(raw) if isinstance(raw, dict) else type(raw).__name__
        raise ValueError(f"the models are {keys}, expected {list(MODEL_IDS)}")
    return {model_id: _parse_repo(model_id, raw[model_id]) for model_id in MODEL_IDS}


def _parse_repo(model_id: str, raw: Any) -> _RepoSpec:
    """One validated manifest repository row (rules: `parse_manifest`)."""
    if not isinstance(raw, dict) or set(raw) != {"owner", "repo", "commit", "files"}:
        raise ValueError(f"{model_id}: a repository needs exactly owner, repo, commit and files")
    owner, repo, commit, files = raw["owner"], raw["repo"], raw["commit"], raw["files"]
    if not isinstance(owner, str) or not owner or not isinstance(repo, str) or not repo:
        raise ValueError(f"{model_id}: owner and repo must be non-empty strings")
    if not isinstance(commit, str) or _COMMIT_RE.fullmatch(commit) is None:
        raise ValueError(f"{model_id}: commit {commit!r} is not 40 lowercase hex characters")
    if not isinstance(files, list) or not files:
        raise ValueError(f"{model_id}: no files")
    parsed = tuple(_parse_file(model_id, entry) for entry in files)
    return _RepoSpec(owner=owner, repo=repo, commit=commit, files=parsed)


def _parse_file(model_id: str, raw: Any) -> _RemoteFile:
    """One validated manifest file row (rules: `parse_manifest`)."""
    if not isinstance(raw, dict) or set(raw) != {"path", "size", "sha256", "module"}:
        raise ValueError(f"{model_id}: a file needs exactly path, size, sha256 and module")
    path, size, sha256, module = raw["path"], raw["size"], raw["sha256"], raw["module"]
    if not isinstance(path, str) or not _is_safe_relative_path(path):
        raise ValueError(f"{model_id}: unsafe file path {path!r}")
    # `bool` is an `int` subclass, and `true` is no size.
    if isinstance(size, bool) or not isinstance(size, int) or size <= 0:
        raise ValueError(f"{model_id}: file {path!r} has size {size!r}")
    if not isinstance(sha256, str) or _SHA256_RE.fullmatch(sha256) is None:
        raise ValueError(f"{model_id}: file {path!r} has sha256 {sha256!r}, not 64 lowercase hex characters")
    if not isinstance(module, str) or not _is_owned(module, _OWNED_NAMESPACES[model_id]):
        raise ValueError(f"{model_id}: file {path!r} runs as module {module!r}, outside the model's namespace")
    return _RemoteFile(path=path, size=size, sha256=sha256, module=module)


def _is_safe_relative_path(path: str) -> bool:
    """Whether `path` is a forward-slash relative path that stays under its root."""
    parts = path.split("/")
    return bool(path) and "\\" not in path and ":" not in path and all(part not in ("", ".", "..") for part in parts)


def _repos() -> dict[str, _RepoSpec]:
    """The validated manifest, read once per process.

    Read on first use, not at import: a damaged manifest must refuse the watermark
    runs, not the backend's start.

    # Raises
    `RuntimeError` when the file is unreadable or `parse_manifest` refuses it. The
    run is refused and nothing is executed.
    """
    global _repos_cache
    with _lock:
        if _repos_cache is not None:
            return _repos_cache
        try:
            repos = parse_manifest(_MANIFEST_PATH.read_text(encoding="utf-8"))
        except (OSError, ValueError) as exc:
            log.error("watermark: refusing the code manifest %s: %s", _MANIFEST_PATH, exc)
            raise RuntimeError(f"Watermark code manifest refused ({_MANIFEST_PATH}): {exc}") from exc
        _repos_cache = repos
        return repos


def code_root(model_dir: Path) -> Path:
    """Checkout root of the downloaded network code under `model_dir`.

    Upstream repository-relative paths are reproduced verbatim underneath, so
    SLBR's `src/networks/resunet.py` lands at
    `<code_root>/src/networks/resunet.py`. The doubled `src` segment is the
    upstream path meeting our directory name and is intentional: the closures
    use package-absolute imports and do not import from a flat dump.
    """
    return model_dir / "src"


def input_size_multiple(model_id: str) -> int:
    """Spatial size divisor the network requires (16 for SLBR/SplitNet, 1 for WDNet)."""
    return _SIZE_MULTIPLE[_validate_model_id(model_id)]


def requires_square_input(model_id: str) -> bool:
    """Whether the network rejects non-square input (SLBR does; see the H/W swap)."""
    return _REQUIRES_SQUARE[_validate_model_id(model_id)]


def require_model_code(model_id: str, model_dir: Path) -> None:
    """Refuse a run whose checkout under `model_dir` does not match the manifest.

    The backend never fetches a missing file: Rust owns the download. Hashing ten
    files totalling ~90 KiB is cheap, and it is the only thing that distinguishes
    a complete checkout from a truncated one.

    This is the run's precondition, deliberately NOT the gate the loader relies
    on: a result computed here says nothing about the bytes `_load_module` will
    execute later, so that function verifies its own read instead.

    # Raises
    `ValueError` for an unknown `model_id`; `RuntimeError` for a refused manifest;
    `FileNotFoundError` naming every missing or mismatching file. The user-facing
    "download it" text and its button are Rust's: it refuses the run before sending
    the request.
    """
    spec = _repos()[_validate_model_id(model_id)]
    root = code_root(model_dir)
    bad = [entry.path for entry in spec.files if not _file_matches(root / Path(entry.path), entry)]
    if bad:
        raise FileNotFoundError(
            f"Watermark model code of {model_id!r} is not downloaded or is damaged under {root}: "
            f"{', '.join(bad)}"
        )


def build_network(model_id: str, model_dir: Path) -> Any:
    """Construct the untrained network of `model_id` as a `torch.nn.Module`.

    The code must already be on disk under `model_dir`. No weights are loaded and no device placement happens here; the caller owns
    both. The constructor arguments are the ones the released checkpoints were
    saved with and are load-bearing: SLBR's `k_center` defaults to 1 in
    `options.py` while the released checkpoint's own `scripts/test.sh` overrides
    it to 2, a difference of 43 459 parameters that fails `load_state_dict`.

    # Raises
    `ValueError` for an unknown `model_id`; `FileNotFoundError` when the code
    has not been downloaded; `RuntimeError` for a refused manifest, when a file
    on disk no longer matches its pinned SHA-256, or when the import or the
    construction fails.
    """
    module = _load_module(_validate_model_id(model_id), model_dir)

    if model_id == "slbr":
        # All eight `args` fields the closure reads are set explicitly - see the
        # docstring. `lr` is only touched by `set_optimizers()`, which we never
        # call, but is cheap to provide.
        args = types.SimpleNamespace(
            use_refine=True,
            k_refine=3,
            k_skip_stage=3,
            mask_mode="res",
            k_center=2,
            bg_mode="res_mask",
            project_mode="simple",
            sim_metric="cos",
            lr=0.001,
        )
        return module.SLBR(args, shared_depth=1, blocks=3, long_skip=True)

    if model_id == "splitnet":
        return module.UnetVMS2AMv4(
            shared_depth=2,
            blocks=3,
            long_skip=True,
            use_vm_decoder=True,
            s2am="vms2am",
        )

    if model_id == "wdnet":
        # `generator(in_channels, out_channels)`; `class WDNet` in the same file
        # is the training driver and hardcodes `.cuda()` - never touch it.
        return module.generator(3, 3)

    raise ValueError(f"Неизвестная модель водяных знаков: {model_id!r}")


# =====================================================================
#  Import plumbing
# =====================================================================
def _load_module(model_id: str, model_dir: Path) -> types.ModuleType:
    """Import (once per process) the module that owns `model_id`'s network class.

    Everything happens under `_lock`, so concurrent first uses cannot race each
    other into a half-initialized `sys.modules` state, and so the shadowing of
    the owned namespace is never observed by another loader.

    The whole closure is read and verified BEFORE anything is registered, and
    the bytes that were hashed are the bytes that get compiled and executed —
    the import system is never handed a path, so a file swapped after
    verification cannot be executed. `sys.modules` is restored to its previous
    contents afterwards, including any entry this loader shadowed.

    # Raises
    `FileNotFoundError` when a manifest file is missing; `RuntimeError` for a
    refused manifest, when a file does not match its pinned size/SHA-256 or when
    execution fails.
    """
    with _lock:
        cached = _loaded_modules.get(model_id)
        if cached is not None:
            return cached

        root = code_root(model_dir)
        spec = _repos()[model_id]
        # Read and verify everything first: a failure here must not leave a
        # partially registered package behind.
        sources = [
            (entry, _read_verified_source(root / Path(entry.path), entry))
            for entry in spec.files
        ]

        saved = _snapshot_owned_namespace(model_id)
        try:
            # Packages first, so a namespaced stub such as `scripts.models.vgg`
            # can be bound onto a parent that already exists.
            for fullname, subdir in _PACKAGE_STUBS[model_id]:
                _make_pkg(fullname, root / subdir)
            _install_module_stubs(model_id)
            for entry, data in sources:
                _exec_source(entry.module, root / Path(entry.path), data)
            module = sys.modules[_NETWORK_MODULE[model_id]]
        finally:
            _restore_owned_namespace(model_id, saved)

        _loaded_modules[model_id] = module
        return module


def _snapshot_owned_namespace(model_id: str) -> dict[str, types.ModuleType]:
    """Copy every `sys.modules` entry this loader is about to own for `model_id`."""
    roots = _OWNED_NAMESPACES[model_id]
    return {name: module for name, module in sys.modules.items() if _is_owned(name, roots)}


def _restore_owned_namespace(model_id: str, saved: dict[str, types.ModuleType]) -> None:
    """Undo every `sys.modules` change inside `model_id`'s owned namespace.

    Names this loader added are removed and names it shadowed are put back, so a
    legitimate `src` / `scripts` / `unet_parts` elsewhere in the process is
    unaffected by a watermark model having been imported. Only the owned roots
    are touched, so genuine third-party imports the closure triggered (torch,
    torchvision, cv2, scipy) are left alone.
    """
    roots = _OWNED_NAMESPACES[model_id]
    for name in [name for name in sys.modules if _is_owned(name, roots)]:
        del sys.modules[name]
    sys.modules.update(saved)


def _is_owned(name: str, roots: tuple[str, ...]) -> bool:
    """Whether the module `name` is one of `roots` or a dotted child of one."""
    return any(name == root or name.startswith(root + ".") for root in roots)


def _make_pkg(fullname: str, path: Path) -> types.ModuleType:
    """Register a package stub in `sys.modules` whose `__path__` is exactly `path`.

    Always installs a fresh stub: an entry that happens to be there already is
    someone else's and is never reused (the caller has snapshotted it and will
    restore it). A single-entry `__path__` is what keeps this repository's own
    Rust `src/` directory (and anything else on `sys.path`) from being merged
    into the package as a namespace portion.

    # Raises
    `RuntimeError` when `fullname`'s parent package has not been created yet.
    """
    module = types.ModuleType(fullname)
    module.__path__ = [str(path)]  # type: ignore[attr-defined]
    module.__package__ = fullname
    parent, _, leaf = fullname.rpartition(".")
    if parent:
        parent_module = sys.modules.get(parent)
        if parent_module is None:
            raise RuntimeError(
                f"Внутренняя ошибка загрузки кода сети: пакет {parent!r} должен быть "
                f"создан раньше, чем {fullname!r}"
            )
        # Required: the import system binds a submodule onto its parent, and a
        # stub parent will not do that for us.
        setattr(parent_module, leaf, module)
    sys.modules[fullname] = module
    return module


def _install_module_stubs(model_id: str) -> set[str]:
    """Fake the training-only modules `model_id`'s closure imports at module level.

    A pre-existing module under one of these names is shadowed unconditionally
    rather than trusted: `vgg`, `dataloader` and `tensorboardX` are generic
    enough that a foreign module of that name would be executed by the closure's
    `from vgg import Vgg16`. The caller restores the shadowed entry afterwards.

    Returns the set of names installed, for logging and tests.
    """
    created: set[str] = set()
    for fullname, attribute in _MODULE_STUBS[model_id]:
        stub = types.ModuleType(fullname)
        # `None` is enough: neither attribute is referenced on the construction
        # or the forward path, only on the training/loss path we never enter.
        setattr(stub, attribute, None)
        parent, _, leaf = fullname.rpartition(".")
        if parent:
            parent_module = sys.modules.get(parent)
            if parent_module is not None:
                setattr(parent_module, leaf, stub)
        sys.modules[fullname] = stub
        created.add(fullname)
    return created


def _exec_source(module_name: str, path: Path, source: bytes) -> types.ModuleType:
    """Execute the verified `source` bytes as `module_name` and register it.

    `path` is used for the module's `__file__` and as the compile filename, so
    tracebacks still point at the file on disk — but the file is NOT reopened:
    only `source`, which the caller has already hashed, is executed.

    # Raises
    `RuntimeError` when the bytes do not compile or raise while executing.
    """
    spec = importlib.util.spec_from_file_location(module_name, path)
    if spec is None:
        raise RuntimeError(f"Не удалось подготовить импорт модуля: {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[module_name] = module
    try:
        code = compile(source, str(path), "exec", dont_inherit=True)
        exec(code, module.__dict__)  # noqa: S102 - hash-pinned upstream source
    except Exception as exc:
        sys.modules.pop(module_name, None)
        raise RuntimeError(
            f"Не удалось выполнить код сети.\nМодуль: {module_name}\nФайл: {path}\n"
            f"Ошибка: {exc}"
        ) from exc
    return module


def _read_verified_source(path: Path, entry: _RemoteFile) -> bytes:
    """Read `path` in full and return the bytes only if they match the manifest.

    This is the single point where a downloaded source file is trusted, and it
    is deliberately the same read whose result gets executed: hashing the file
    and then letting the import system reopen it would leave a window in which
    the executed bytes were never hashed.

    # Raises
    `FileNotFoundError` when the file is absent or unreadable; `RuntimeError`
    when its size or SHA-256 does not match the pinned manifest.
    """
    try:
        data = path.read_bytes()
    except OSError as exc:
        raise FileNotFoundError(
            "Код сети не загружен или недоступен. Скачайте код модели ещё раз.\n"
            f"Файл: {path}\nОшибка: {exc}"
        ) from exc

    actual = hashlib.sha256(data).hexdigest()
    if len(data) != entry.size or actual != entry.sha256:
        log.error(
            "watermark: integrity check failed for %s (expected %d bytes / %s, got %d bytes / %s)",
            path,
            entry.size,
            entry.sha256,
            len(data),
            actual,
        )
        raise RuntimeError(
            "Проверка целостности кода сети не пройдена — файл не будет выполнен.\n"
            f"Файл: {path}\n"
            f"Ожидалось: {entry.size} байт, SHA-256 {entry.sha256}\n"
            f"Получено:  {len(data)} байт, SHA-256 {actual}"
        )
    return data


# =====================================================================
#  File checks
# =====================================================================
def _file_matches(path: Path, entry: _RemoteFile) -> bool:
    """Whether `path` exists with exactly the manifest's size and digest."""
    try:
        if not path.is_file() or path.stat().st_size != entry.size:
            return False
        return _sha256_file(path) == entry.sha256
    except OSError:
        return False


def _sha256_file(path: Path) -> str:
    """Hex SHA-256 of `path`, read in 1 MiB chunks."""
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _validate_model_id(model_id: str) -> str:
    """Return `model_id` unchanged, or raise for anything outside `MODEL_IDS`."""
    if model_id not in MODEL_IDS:
        raise ValueError(
            f"Неизвестная модель удаления водяных знаков: {model_id!r}. "
            f"Доступны: {', '.join(MODEL_IDS)}"
        )
    return model_id
