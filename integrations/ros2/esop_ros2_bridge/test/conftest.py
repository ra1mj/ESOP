from pathlib import Path
import tempfile

import pytest


@pytest.fixture
def socket_dir():
    # macOS sun_path has only 104 bytes. A pytest path can already exceed it.
    with tempfile.TemporaryDirectory(prefix="esop-", dir="/tmp") as path:
        yield Path(path)
