"""
Package: modules/ai_backend/inpaint/fibo2_edit

Purpose:
Fibo 2.0 Edit Turbo (Bria, 8.2B single-stream DiT) for the Python AI backend: a
region of the page plus a plain instruction becomes one edited region, from the
BF16 or GGUF DiT of the Comfy key layout. Reached through
`ipc/handlers/fibo2_edit.py`.

Module layout (dependency direction strictly downwards; see `MODULE_README.md`):

- `config.py` - reference constants, `Fibo2DitConfig`, the header -> config derivation, the block table.
- `dit.py`    - `Fibo2Dit` and its meta build.
- `text_encoder.py` - the prompt, the tower's input, the bundles.
- `params.py`, `wire.py` - typed options; the one wire mapping.
- `large_model.py` - the model as the large-model manager sees it.
- `service.py` - `Fibo2EditService`: this model's seams of `edit_engine.vl_service`.
- `region.py` - the region editor: the mask rule and the answer.

Notes:
- Importing the package does NOT import torch; `dit.py` does, so a torch-free
  module reaches it only inside a function.
"""

from __future__ import annotations
