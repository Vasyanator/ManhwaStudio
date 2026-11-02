"""
File: modules/ai_backend/reline/test_service.py

Purpose:
Unit tests for the Reline service's model precondition: the backend never downloads a model,
so an upscale without a usable `upscale.model_path` is refused.

Main responsibilities:
- verify constructing the service touches nothing and reports `ready`;
- verify an enabled upscale requires an absolute `model_path` with a model suffix, on disk;
- verify the removed `model_name` / `model_url` fields select nothing;
- verify a disabled upscale needs no model.

Notes:
Paths live in a temporary directory; the third-party `reline` package is never imported,
because every case stops at or before building the pipeline.
"""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from modules.ai_backend.reline import service as reline_service


class RelineModelPathTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.model = self.root / "2x_model.pth"
        self.model.write_bytes(b"weights")
        self.service = reline_service.RelineService()

    def _pipeline(self, upscale: dict[str, object]) -> list[dict[str, object]]:
        return self.service._build_pipeline_json(self.root / "in.png", self.root / "out.png", {"upscale": upscale})

    def test_health_reports_ready_and_no_model_state(self) -> None:
        self.assertEqual(self.service.health(), {"ready": True})

    def test_the_named_checkpoint_reaches_the_upscale_node(self) -> None:
        nodes = self._pipeline({"enabled": True, "model_path": str(self.model)})

        upscale = next(node for node in nodes if node["type"] == "upscale")
        self.assertEqual(upscale["options"]["model"], str(self.model))

    def test_a_missing_model_path_is_refused(self) -> None:
        for upscale in ({"enabled": True}, {"enabled": True, "model_path": ""}, {"enabled": True, "model_path": "  "}, {"enabled": True, "model_path": None}):
            with self.subTest(upscale=upscale):
                with self.assertRaisesRegex(ValueError, "upscale.model_path"):
                    self._pipeline(upscale)

    def test_the_removed_fields_select_nothing(self) -> None:
        with self.assertRaisesRegex(ValueError, "upscale.model_path"):
            self._pipeline({"enabled": True, "model_name": "2x_model", "model_url": "https://example.invalid/2x_model.pth"})

    def test_a_relative_model_path_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "absolute"):
            self._pipeline({"enabled": True, "model_path": "Reline/2x_model.pth"})

    def test_an_unsupported_suffix_is_refused(self) -> None:
        with self.assertRaisesRegex(ValueError, "suffix"):
            self._pipeline({"enabled": True, "model_path": str(self.root / "model.tar.xz")})

    def test_a_file_that_is_not_on_disk_is_refused_naming_it(self) -> None:
        missing = self.root / "absent.safetensors"
        with self.assertRaisesRegex(FileNotFoundError, "absent.safetensors"):
            self._pipeline({"enabled": True, "model_path": str(missing)})

    def test_process_refuses_before_running_a_pipeline(self) -> None:
        image = self.root / "in.png"
        image.write_bytes(b"not read")
        with self.assertLogs(reline_service.log, level="ERROR"), self.assertRaisesRegex(ValueError, "upscale.model_path"):
            self.service.process_image_file(
                image_path=str(image), output_path=str(self.root / "out.png"), params={"upscale": {"enabled": True}}
            )

    def test_a_disabled_upscale_needs_no_model(self) -> None:
        nodes = self._pipeline({"enabled": False})

        self.assertEqual([node["type"] for node in nodes], ["file_reader", "file_writer"])


if __name__ == "__main__":
    unittest.main()
