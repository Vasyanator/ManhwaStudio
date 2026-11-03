"""
File: modules/ai_backend/inpaint/zits/vendor/__init__.py

Purpose:
The ZITS inference networks vendored from DQiaole/ZITS_inpainting
(Apache-2.0). See `MODULE_README.md` here for the source commit, the file map
and the modifications.

Notes:
Re-exports nothing, so importing the package does not import torch: the
service imports `single_image` (and the network modules) when it loads.
"""
