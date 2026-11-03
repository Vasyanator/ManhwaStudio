"""
File: modules/ai_backend/inpaint/edit_engine/__init__.py

Purpose:
Model-neutral parts of the two-handle region-edit models (FLUX.3 klein and the
models built beside it): the FLUX.2-family image autoencoder, DiT timestep and
rope math, image <-> tensor conversion, the phase observer, the weight sources,
the wire field readers, the spec parts, the GGUF DiT header checks, the region
plumbing and the service core. See `MODULE_README.md`.

Notes:
Importing this package does NOT import torch and re-exports nothing: callers
import the submodule they need (`MODULE_README.md` lists which are torch-free),
and tests patch names on the defining submodule.
"""
