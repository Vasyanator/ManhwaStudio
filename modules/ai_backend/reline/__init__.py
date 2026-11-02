"""
Package: modules/ai_backend/reline

Reline super-resolution / image-processing adapter for the Python AI backend.
`service.py` owns pipeline construction for the `reline.process` IPC method; the
model catalog and the checkpoint downloads are the application's (Rust).

Intentionally empty: no re-exports and no submodule imports, so importing this
package never pulls in the Reline pipeline or its Torch dependency. Import
`modules.ai_backend.reline.service` explicitly when the service is needed.
"""

from __future__ import annotations
