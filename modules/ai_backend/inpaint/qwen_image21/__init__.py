"""
Package: modules/ai_backend/inpaint/qwen_image21

Purpose:
Qwen Image 2.1 Turbo for the Python AI backend: an instruction plus reference
images -> image, 8 fixed DiT passes without guidance. See `MODULE_README.md`.

Module layout (dependency direction strictly downwards):

- `config.py`    - torch-free facts: the sigma table, `DitConfig`, `TokenLayout`, DiT key rules.
- `kv_cache.py`  - torch-free at import: `kv_host_bytes`, `KvStore`.
- `dit.py`       - `QwenImage21Dit`, `QwenBlock`, the header checks and the meta build of a DiT file.
- `vae.py`       - `QwenVae`: the 16x RGBA autoencoder of one image.
- `text_encoder.py` - the template, the batch, the raw layer, the size of a reference.
- `params.py`, `wire.py` - typed options; the one wire mapping.
- `large_model.py` - the model as the large-model manager sees it.
- `service.py`   - `Qwen21EditService`: this model's seams of `edit_engine.vl_service`.
- `region.py`    - the region editor and the answer.

Notes:
Importing this package does NOT import torch and re-exports nothing: callers
import the submodule they need.
"""
