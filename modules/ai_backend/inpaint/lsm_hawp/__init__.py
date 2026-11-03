"""
File: modules/ai_backend/inpaint/lsm_hawp/__init__.py

Purpose:
The LSM-HAWP wireframe detector, vendored from DQiaole/ZITS_inpainting
`src/lsm_hawp/` (Apache-2.0), shared by the ZITS and ZITS++ services as their
line prior. See `MODULE_README.md` for the source commit and the modifications.

Notes:
Re-exports nothing, so importing the package does not import torch: callers
import `loader` (and `model_config` for the input normalization) directly.
"""
