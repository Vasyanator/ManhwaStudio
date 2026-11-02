"""
File: modules/ai_backend/runtime/test_paths.py

Purpose:
Characterization tests for the on-disk model roots resolved from
`runtime/paths.py`.

Main responsibilities:
- pin the FLUX.3 klein package root the application's model catalog downloads
  into (Rust `ms_config::flux3_klein_dir`, sent as `source_root`) to
  `side_models_root()/FLUX.3-image-klein`; the backend owns no FLUX.3 path of
  its own, so this is a mirror of the Rust layout, not a backend constant;
- pin the root `config.py` constants that still list the FLUX.1-Fill and watermark
  directories for folder creation to `side_models_root()`.

Notes:
- Read-only: nothing is created or written. Importing root `config` is what
  the backend itself does at startup (it creates the model folders it lists).
"""

from __future__ import annotations

import os
import unittest
from pathlib import Path

import config
from modules.ai_backend.runtime import paths


def _expected_side_dir(name: str) -> Path:
    """`program_root()/ManhwaStudio_AI_Models/side_models/<name>`, spelled out literally."""
    return paths.program_root() / "ManhwaStudio_AI_Models" / "side_models" / name


class SideModelsRootTest(unittest.TestCase):
    def test_side_models_root_is_under_program_root(self) -> None:
        self.assertEqual(paths.side_models_root(), paths.program_root() / "ManhwaStudio_AI_Models" / "side_models")
        self.assertEqual(paths.side_models_root(), Path(config.SIDE_MODELS_DIR))

    def test_config_program_dir_matches_program_root(self) -> None:
        self.assertEqual(Path(config.program_dir), paths.program_root())


class ConsumerDirectoriesTest(unittest.TestCase):
    def test_flux_fill_dirs(self) -> None:
        self.assertEqual(config.FLUX_FILL_DIR, os.fspath(_expected_side_dir("FLUX.1-Fill-dev-GGUF")))
        self.assertEqual(config.FLUX_FILL_COMPONENTS_DIR, os.fspath(_expected_side_dir("FLUX.1-Fill-dev-GGUF") / "components"))

    def test_flux3_package_root(self) -> None:
        # The Rust catalog's default FLUX.3 klein root (`ms_config::flux3_klein_dir`).
        root = paths.side_models_root() / "FLUX.3-image-klein"
        self.assertEqual(root, Path(config.SIDE_MODELS_DIR) / "FLUX.3-image-klein")
        self.assertEqual(root, _expected_side_dir("FLUX.3-image-klein"))

    def test_watermark_dir(self) -> None:
        self.assertEqual(Path(config.WATERMARK_DIR), _expected_side_dir("WatermarkRemoval"))


if __name__ == "__main__":
    unittest.main()
