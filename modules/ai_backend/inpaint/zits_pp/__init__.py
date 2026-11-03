"""
File: modules/ai_backend/inpaint/zits_pp/__init__.py

Purpose:
ZITS++ mask inpainting (`inpaint.zits_pp`). Re-exports the service; importing
the package does not import torch (the service imports it lazily).
"""

from .service import MODEL_ROLES, ZitsPpInpaintService

__all__ = ["MODEL_ROLES", "ZitsPpInpaintService"]
