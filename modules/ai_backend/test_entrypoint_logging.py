"""
File: modules/ai_backend/test_entrypoint_logging.py

Purpose:
Pins the on-disk half of the backend's error contract: `ai_backend.py`
`_configure_logging` keeps a traceback in the error log whoever started the process.

Notes:
Runs in a subprocess because `logging.basicConfig` configures the root logger of the
whole process. The log path is a temporary one; the program's own log is never opened.
"""

from __future__ import annotations

import subprocess
import sys
import tempfile
from pathlib import Path

from modules.ai_backend.runtime.paths import program_root

_CHILD = """
import logging, runpy, sys
from pathlib import Path

entrypoint = runpy.run_path(sys.argv[1], run_name="entrypoint_under_test")
entrypoint["_configure_logging"](Path(sys.argv[2]))
log = logging.getLogger("modules.ai_backend.ipc.dispatcher")
log.info("an ordinary line")
log.warning("a warning line")
try:
    raise RuntimeError("the raw failure")
except RuntimeError:
    log.exception("IPC request failed: method=%s id=%s", "test.method", 7)
"""


def _run_child(log_path: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-c", _CHILD, str(program_root() / "ai_backend.py"), str(log_path)],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )


def test_an_error_reaches_the_file_with_its_traceback_and_stays_on_stderr() -> None:
    with tempfile.TemporaryDirectory(prefix="ms-backend-log-") as directory:
        log_path = Path(directory) / "backend-errors.log"
        completed = _run_child(log_path)
        assert completed.returncode == 0, completed.stderr[-2000:]
        text = log_path.read_text(encoding="utf-8")
    assert "[ERROR] modules.ai_backend.ipc.dispatcher: IPC request failed: method=test.method id=7" in text
    assert "Traceback (most recent call last)" in text
    assert "RuntimeError: the raw failure" in text
    # The file holds errors only; the rest of the log stays on the stream.
    assert "an ordinary line" not in text
    assert "a warning line" not in text
    assert "an ordinary line" in completed.stderr
    assert "RuntimeError: the raw failure" in completed.stderr


def test_an_unwritable_error_log_never_fails_the_process() -> None:
    with tempfile.TemporaryDirectory(prefix="ms-backend-log-") as directory:
        completed = _run_child(Path(directory) / "missing-directory" / "backend-errors.log")
    assert completed.returncode == 0, completed.stderr[-2000:]
    assert "RuntimeError: the raw failure" in completed.stderr
