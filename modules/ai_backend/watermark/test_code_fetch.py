"""
File: modules/ai_backend/watermark/test_code_fetch.py

Purpose:
Unit tests for the verification and import of the upstream watermark-removal
network code.

Main responsibilities:
- verify `code_manifest.json`, the pins Rust reads too, is self-consistent (no
  `__init__.py`, dependency order, every registered name inside the model's owned
  namespace) and that unknown model ids are rejected everywhere;
- verify the loader refuses the WHOLE manifest over any entry that could not be a
  pin: a commit that is not 40 lowercase hex, a digest that is not 64, a bad size,
  an unsafe path, a module outside the namespace, an unknown key; and that a
  refused manifest refuses the run instead of executing anything;
- verify `require_model_code` refuses a missing or mismatching checkout, naming
  the files;
- verify the loader executes only bytes it has just hashed (a file tampered with
  after a passing `require_model_code` is still refused), never reuses a
  pre-existing `src` / `unet_parts` / `tensorboardX`, and restores `sys.modules`
  to its previous contents afterwards;
- verify the per-model size/square contracts and the on-disk layout.

Notes:
- `model_dir` is a temporary directory, so no test writes into the user's model
  tree, and nothing here needs the network, torch or weights.
- The real manifest pins the real upstream digests, which an offline test cannot
  reproduce. The load tests therefore substitute a synthetic closure with the same
  SHAPE as the real one (a package tree for SLBR/SplitNet, top-level modules for
  WDNet) so the import machinery runs unmodified without torch.
"""

from __future__ import annotations

import copy
import hashlib
import json
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest.mock import patch

from modules.ai_backend.watermark import code_fetch as cf


class ManifestTests(unittest.TestCase):
    """The pinned manifest is itself a contract; a typo in it is a security bug."""

    def test_the_shipped_manifest_passes_the_loader(self) -> None:
        repos = cf.parse_manifest(cf._MANIFEST_PATH.read_text(encoding="utf-8"))
        self.assertEqual(tuple(repos), cf.MODEL_IDS)
        self.assertEqual(cf.MODEL_IDS, ("slbr", "wdnet", "splitnet"))

    def test_no_upstream_init_files_are_fetched(self) -> None:
        # The upstream package inits pull tensorboardX / pytorch_ssim /
        # scipy.misc.imread, none of which exist in this environment.
        for model_id in cf.MODEL_IDS:
            for entry in cf._repos()[model_id].files:
                self.assertNotIn("__init__.py", entry.path, f"{model_id}: {entry.path}")

    def test_unknown_model_is_rejected_everywhere(self) -> None:
        for call in (cf.input_size_multiple, cf.requires_square_input):
            with self.subTest(call=call.__name__):
                with self.assertRaises(ValueError):
                    call("bogus")
        for call in (cf.require_model_code, cf.build_network):
            with self.subTest(call=call.__name__):
                with self.assertRaises(ValueError):
                    call("bogus", Path("/m/wm/bogus"))

    def test_size_and_shape_contracts(self) -> None:
        self.assertEqual(cf.input_size_multiple("slbr"), 16)
        self.assertEqual(cf.input_size_multiple("splitnet"), 16)
        self.assertEqual(cf.input_size_multiple("wdnet"), 1)
        self.assertTrue(cf.requires_square_input("slbr"))
        self.assertFalse(cf.requires_square_input("wdnet"))
        self.assertFalse(cf.requires_square_input("splitnet"))


class ManifestValidationTests(unittest.TestCase):
    """The manifest decides what gets executed: an entry that is no pin refuses all of it."""

    def setUp(self) -> None:
        self.raw = json.loads(cf._MANIFEST_PATH.read_text(encoding="utf-8"))

    def _refused(self, pattern: str) -> None:
        with self.assertRaisesRegex(ValueError, pattern):
            cf.parse_manifest(json.dumps(self.raw))

    def test_a_commit_must_be_a_full_lowercase_sha(self) -> None:
        for commit in ("main", "47c665f", "47C665F1855AB6624CD52B28CEFA797A9C8B96F7", "g" * 40, "a" * 41, 7):
            with self.subTest(commit=commit):
                self.raw["slbr"]["commit"] = commit
                self._refused("commit")

    def test_a_digest_must_be_a_full_lowercase_sha256(self) -> None:
        for digest in ("", "abc", "A" * 64, "g" * 64, "a" * 65, None):
            with self.subTest(digest=digest):
                self.raw["wdnet"]["files"][0]["sha256"] = digest
                self._refused("sha256")

    def test_a_trailing_newline_is_no_valid_hash(self) -> None:
        # `$` would accept it; the loader's check is `fullmatch`.
        self.raw["wdnet"]["commit"] = "a" * 40 + "\n"
        self._refused("commit")

    def test_a_size_must_be_a_positive_integer(self) -> None:
        for size in (0, -1, True, "1752", 1.5, None):
            with self.subTest(size=size):
                self.raw["slbr"]["files"][0]["size"] = size
                self._refused("size")

    def test_a_path_must_stay_under_the_checkout(self) -> None:
        for path in ("", "../x.py", "src/../../x.py", "/etc/x.py", "src\\x.py", "C:/x.py", "src//x.py", "./x.py", 7):
            with self.subTest(path=path):
                self.raw["slbr"]["files"][0]["path"] = path
                self._refused("unsafe file path")

    def test_a_module_must_stay_in_the_owned_namespace(self) -> None:
        for module in ("", "os", "srcfoo.x", "scripts.models.unet", None):
            with self.subTest(module=module):
                self.raw["slbr"]["files"][0]["module"] = module
                self._refused("namespace")

    def test_the_model_set_is_exact(self) -> None:
        extra = copy.deepcopy(self.raw)
        extra["other"] = extra["slbr"]
        del self.raw["wdnet"]
        self._refused("expected")
        self.raw = extra
        self._refused("expected")

    def test_an_unknown_key_is_refused_as_rust_refuses_it(self) -> None:
        self.raw["slbr"]["url"] = "https://example.invalid"
        self._refused("exactly")

    def test_a_missing_key_is_refused(self) -> None:
        del self.raw["slbr"]["files"][0]["sha256"]
        self._refused("exactly")

    def test_an_empty_closure_is_refused(self) -> None:
        self.raw["slbr"]["files"] = []
        self._refused("no files")

    def test_text_that_is_no_manifest_is_refused(self) -> None:
        for text in ("{not json", "[]", "null"):
            with self.subTest(text=text):
                with self.assertRaises(ValueError):
                    cf.parse_manifest(text)

    def test_a_refused_manifest_refuses_the_run_and_is_not_cached(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "code_manifest.json"
            bad.write_text("{}", encoding="utf-8")
            with patch.object(cf, "_MANIFEST_PATH", bad), patch.object(cf, "_repos_cache", None):
                with self.assertLogs(cf.log, level="ERROR"), self.assertRaisesRegex(RuntimeError, "manifest"):
                    cf.require_model_code("slbr", Path(tmp))
                with self.assertLogs(cf.log, level="ERROR"), self.assertRaisesRegex(RuntimeError, "manifest"):
                    cf.build_network("slbr", Path(tmp))
                self.assertIsNone(cf._repos_cache)

    def test_an_unreadable_manifest_refuses_the_run(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            with patch.object(cf, "_MANIFEST_PATH", Path(tmp) / "absent.json"), patch.object(cf, "_repos_cache", None):
                with self.assertLogs(cf.log, level="ERROR"), self.assertRaisesRegex(RuntimeError, "manifest"):
                    cf.require_model_code("slbr", Path(tmp))


class _TempRootTestCase(unittest.TestCase):
    """Base class giving each test its own temporary `model_dir`."""

    MODEL = "slbr"

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.model_dir = self.root / self.MODEL


class LayoutTests(unittest.TestCase):
    def test_code_root_reproduces_the_upstream_path(self) -> None:
        model_dir = Path("/m/wm/slbr")
        root = cf.code_root(model_dir)
        self.assertEqual(root, model_dir / "src")
        # SLBR's files are `src/networks/*.py` upstream, so the checkout root
        # name and the upstream prefix stack up. That is intentional.
        self.assertEqual(
            root / Path("src/networks/resunet.py"),
            model_dir / "src" / "src" / "networks" / "resunet.py",
        )


class PackageStubTests(unittest.TestCase):
    """`_make_pkg` is what keeps this repo's own Rust `src/` out of the package."""

    def test_pinned_path_has_exactly_one_entry(self) -> None:
        with patch.dict(sys.modules, {}, clear=False):
            created = cf._make_pkg("ms_watermark_stub_pkg", Path("/nowhere/one"))
            self.addCleanup(sys.modules.pop, "ms_watermark_stub_pkg", None)
            self.assertEqual(list(created.__path__), ["/nowhere/one"])

    def test_child_is_bound_onto_its_parent(self) -> None:
        cf._make_pkg("ms_watermark_stub_parent", Path("/nowhere/a"))
        self.addCleanup(sys.modules.pop, "ms_watermark_stub_parent", None)
        child = cf._make_pkg("ms_watermark_stub_parent.leaf", Path("/nowhere/a/leaf"))
        self.addCleanup(sys.modules.pop, "ms_watermark_stub_parent.leaf", None)

        parent = sys.modules["ms_watermark_stub_parent"]
        self.assertIs(getattr(parent, "leaf"), child)

    def test_an_existing_entry_is_replaced_never_reused(self) -> None:
        # Reusing whatever sits under a generic name is exactly how unverified
        # code would get a foothold; the caller snapshots and restores instead.
        foreign = types.ModuleType("ms_watermark_stub_foreign")
        foreign.__path__ = ["/nowhere/b"]  # type: ignore[attr-defined]
        with patch.dict(sys.modules, {"ms_watermark_stub_foreign": foreign}):
            fresh = cf._make_pkg("ms_watermark_stub_foreign", Path("/nowhere/b"))
            self.assertIsNot(fresh, foreign)
            self.assertIs(sys.modules["ms_watermark_stub_foreign"], fresh)

    def test_missing_parent_is_an_explicit_error(self) -> None:
        with self.assertRaises(RuntimeError):
            cf._make_pkg("ms_watermark_absent_parent.child", Path("/nowhere/c"))
        sys.modules.pop("ms_watermark_absent_parent.child", None)


class ModuleStubTests(unittest.TestCase):
    """Training-only imports are faked deterministically, never trusted from the process."""

    def test_wdnet_stubs_are_created_and_reported(self) -> None:
        created = cf._install_module_stubs("wdnet")
        self.addCleanup(lambda: [sys.modules.pop(n, None) for n in created])

        self.assertEqual(created, {"dataloader", "tensorboardX", "vgg"})
        self.assertIsNone(sys.modules["tensorboardX"].SummaryWriter)

    def test_a_pre_existing_module_is_shadowed_for_the_import(self) -> None:
        # `vgg` / `dataloader` / `tensorboardX` are generic enough that a foreign
        # module of that name would otherwise be executed by the closure's
        # `from vgg import Vgg16`. It is shadowed here and restored by the caller.
        sentinel = types.ModuleType("tensorboardX")
        with patch.dict(sys.modules, {"tensorboardX": sentinel}):
            created = cf._install_module_stubs("wdnet")
            self.assertIn("tensorboardX", created)
            self.assertIsNot(sys.modules["tensorboardX"], sentinel)

    def test_splitnet_stub_is_namespaced_under_the_owned_root(self) -> None:
        self.assertEqual(cf._MODULE_STUBS["splitnet"], (("scripts.models.vgg", "Vgg16"),))
        self.assertTrue(cf._is_owned("scripts.models.vgg", cf._OWNED_NAMESPACES["splitnet"]))


class OwnedNamespaceTests(unittest.TestCase):
    """Every name the loader registers must fall inside its owned roots."""

    def test_manifest_modules_and_stubs_are_all_owned(self) -> None:
        for model_id in cf.MODEL_IDS:
            roots = cf._OWNED_NAMESPACES[model_id]
            names = [entry.module for entry in cf._repos()[model_id].files]
            names += [fullname for fullname, _attr in cf._MODULE_STUBS[model_id]]
            names += [fullname for fullname, _sub in cf._PACKAGE_STUBS[model_id]]
            names.append(cf._NETWORK_MODULE[model_id])
            for name in names:
                with self.subTest(model=model_id, module=name):
                    self.assertTrue(cf._is_owned(name, roots))

    def test_ownership_matches_on_dotted_children_only(self) -> None:
        self.assertTrue(cf._is_owned("src", ("src",)))
        self.assertTrue(cf._is_owned("src.networks.blocks", ("src",)))
        self.assertFalse(cf._is_owned("srcfoo", ("src",)))
        self.assertFalse(cf._is_owned("torch", ("src",)))

    def test_network_module_is_the_last_file_of_each_manifest(self) -> None:
        # The manifest is in dependency order, so the network module is loaded
        # last; a reordering that breaks that would break the import chain.
        for model_id in cf.MODEL_IDS:
            with self.subTest(model=model_id):
                self.assertEqual(
                    cf._repos()[model_id].files[-1].module, cf._NETWORK_MODULE[model_id]
                )


# Synthetic closures: two shapes, matching the two real ones (a package tree
# like SLBR/SplitNet, and top-level modules like WDNet). Neither needs torch.
_SYNTHETIC_PACKAGE_SOURCES: dict[str, bytes] = {
    "src/utils/model_init.py": b"INIT_MARKER = 'verified-model-init'\n",
    "src/networks/blocks.py": (
        b"from src.utils.model_init import INIT_MARKER\n"
        b"BLOCK_MARKER = 'verified-blocks'\n"
    ),
    "src/networks/resunet.py": (
        b"from src.networks.blocks import BLOCK_MARKER, INIT_MARKER\n"
        b"class SLBR:\n"
        b"    def __init__(self, args, shared_depth, blocks, long_skip):\n"
        b"        self.args = args\n"
        b"        self.provenance = (INIT_MARKER, BLOCK_MARKER)\n"
    ),
}

_SYNTHETIC_TOPLEVEL_SOURCES: dict[str, bytes] = {
    "unet_parts.py": b"PARTS_MARKER = 'verified-unet-parts'\n",
    "WDNet.py": (
        b"from unet_parts import *\n"
        b"from tensorboardX import SummaryWriter\n"
        b"def generator(in_ch, out_ch):\n"
        b"    return ('wdnet', in_ch, out_ch, PARTS_MARKER, SummaryWriter)\n"
    ),
}


class _SyntheticClosureTestCase(_TempRootTestCase):
    """Installs a synthetic, hash-pinned closure on disk for one model id."""

    MODEL = "slbr"
    SOURCES = _SYNTHETIC_PACKAGE_SOURCES

    def setUp(self) -> None:
        super().setUp()
        real = cf._repos()[self.MODEL]
        by_path = {entry.path: entry for entry in real.files}
        files = tuple(
            cf._RemoteFile(
                path, len(data), hashlib.sha256(data).hexdigest(), by_path[path].module
            )
            for path, data in self.SOURCES.items()
        )
        spec = cf._RepoSpec(real.owner, real.repo, real.commit, files)
        repos_patch = patch.dict(cf._repos(), {self.MODEL: spec})
        repos_patch.start()
        self.addCleanup(repos_patch.stop)

        root = cf.code_root(self.model_dir)
        for path, data in self.SOURCES.items():
            dest = root / Path(path)
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(data)

        cf._loaded_modules.pop(self.MODEL, None)
        self.addCleanup(cf._loaded_modules.pop, self.MODEL, None)

    def _owned_names_now(self) -> set[str]:
        roots = cf._OWNED_NAMESPACES[self.MODEL]
        return {name for name in sys.modules if cf._is_owned(name, roots)}


class RequireModelCodeTests(_SyntheticClosureTestCase):
    """A run needs the whole checkout; the backend never fetches a missing file."""

    def test_a_complete_checkout_passes(self) -> None:
        cf.require_model_code(self.MODEL, self.model_dir)

    def test_a_missing_directory_is_refused(self) -> None:
        with self.assertRaises(FileNotFoundError):
            cf.require_model_code(self.MODEL, self.root / "absent")

    def test_a_missing_file_is_refused_naming_it(self) -> None:
        (cf.code_root(self.model_dir) / "src" / "utils" / "model_init.py").unlink()
        with self.assertRaisesRegex(FileNotFoundError, "src/utils/model_init.py"):
            cf.require_model_code(self.MODEL, self.model_dir)

    def test_a_file_with_other_bytes_is_refused_naming_it(self) -> None:
        target = cf.code_root(self.model_dir) / "src" / "networks" / "blocks.py"
        target.write_bytes(b"X" * target.stat().st_size)
        with self.assertRaisesRegex(FileNotFoundError, "src/networks/blocks.py"):
            cf.require_model_code(self.MODEL, self.model_dir)

    def test_build_network_refuses_an_incomplete_checkout(self) -> None:
        with self.assertRaises(FileNotFoundError):
            cf.build_network(self.MODEL, self.root / "absent")


class VerifiedExecutionTests(_SyntheticClosureTestCase):
    """The bytes that were hashed are the bytes that run, and nothing leaks."""

    def test_closure_loads_and_the_network_is_constructed(self) -> None:
        net = cf.build_network("slbr", self.model_dir)
        self.assertEqual(net.provenance, ("verified-model-init", "verified-blocks"))

    def test_no_owned_name_survives_the_import(self) -> None:
        before = self._owned_names_now()
        cf.build_network("slbr", self.model_dir)
        self.assertEqual(self._owned_names_now(), before)

    def test_a_pre_existing_entry_is_restored_and_never_reused(self) -> None:
        # The program root really can be on `sys.path` in this process
        # (`inpaint/lama.py::_prepare_runtime_paths` puts it there) and this
        # repository's root contains a directory named `src/`.
        sentinel = types.ModuleType("src")
        sentinel.MARKER = "outsider"  # type: ignore[attr-defined]
        with patch.dict(sys.modules, {"src": sentinel}):
            net = cf.build_network("slbr", self.model_dir)
            self.assertEqual(net.provenance, ("verified-model-init", "verified-blocks"))
            self.assertIs(sys.modules["src"], sentinel)

    def test_a_second_construction_works_after_the_namespace_was_restored(self) -> None:
        first = cf.build_network("slbr", self.model_dir)
        second = cf.build_network("slbr", self.model_dir)
        self.assertEqual(first.provenance, second.provenance)

    def test_a_tampered_file_is_refused_even_if_a_prior_check_passed(self) -> None:
        # TOCTOU: `require_model_code` hashes and releases the files; the loader
        # must not act on that verdict but verify the bytes it is about to run.
        cf.require_model_code("slbr", self.model_dir)
        target = cf.code_root(self.model_dir) / "src" / "networks" / "resunet.py"
        original = target.read_bytes()
        target.write_bytes(b"X" * len(original))

        with self.assertRaises(RuntimeError) as caught:
            cf.build_network("slbr", self.model_dir)

        self.assertIn("целостности", str(caught.exception))
        self.assertEqual(self._owned_names_now(), set())

    def test_a_missing_file_is_a_file_not_found_error(self) -> None:
        (cf.code_root(self.model_dir) / "src" / "utils" / "model_init.py").unlink()
        with self.assertRaises(FileNotFoundError):
            cf.build_network("slbr", self.model_dir)

    def test_read_verified_source_returns_exactly_the_hashed_bytes(self) -> None:
        entry = cf._repos()["slbr"].files[0]
        path = cf.code_root(self.model_dir) / Path(entry.path)
        self.assertEqual(cf._read_verified_source(path, entry), path.read_bytes())

    def test_read_verified_source_rejects_a_same_length_mutation(self) -> None:
        entry = cf._repos()["slbr"].files[0]
        path = cf.code_root(self.model_dir) / Path(entry.path)
        path.write_bytes(b"Z" * entry.size)
        with self.assertRaises(RuntimeError):
            cf._read_verified_source(path, entry)


class WdnetTopLevelLoadTests(_SyntheticClosureTestCase):
    """WDNet's modules are top-level upstream names — the riskiest case."""

    MODEL = "wdnet"
    SOURCES = _SYNTHETIC_TOPLEVEL_SOURCES

    def test_closure_loads_and_uses_the_verified_unet_parts(self) -> None:
        net = cf.build_network("wdnet", self.model_dir)
        self.assertEqual(net[:4], ("wdnet", 3, 3, "verified-unet-parts"))

    def test_a_pre_existing_unet_parts_is_shadowed_and_then_restored(self) -> None:
        # `_exec_module_from_path` used to return whatever was registered under
        # this generic name, which defeated the verified-code closure entirely.
        foreign = types.ModuleType("unet_parts")
        foreign.PARTS_MARKER = "attacker"  # type: ignore[attr-defined]
        with patch.dict(sys.modules, {"unet_parts": foreign}):
            net = cf.build_network("wdnet", self.model_dir)
            self.assertEqual(net[3], "verified-unet-parts")
            self.assertIs(sys.modules["unet_parts"], foreign)

    def test_training_only_stubs_do_not_stay_registered(self) -> None:
        # `vgg` and `dataloader` are far too generic to leave in a long-lived
        # backend process. Compared against the snapshot rather than asserted
        # absent, so a genuinely installed `tensorboardX` does not break this.
        before = {name: sys.modules[name] for name in self._owned_names_now()}
        cf.build_network("wdnet", self.model_dir)
        after = {name: sys.modules[name] for name in self._owned_names_now()}
        self.assertEqual(after, before)
        self.assertNotIn("ms_watermark_wdnet_net", sys.modules)


if __name__ == "__main__":
    unittest.main()
