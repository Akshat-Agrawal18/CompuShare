from __future__ import annotations

import os
import pathlib
import sys

import pytest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE.parents[2] / "tools"))

from engine_client import Engine  # noqa: E402


def _env(name: str) -> str:
    v = os.environ.get(name)
    if not v:
        pytest.skip(f"{name} not set (run through ctest)")
    return v


@pytest.fixture(scope="session")
def engine_bin() -> str:
    return _env("CS_ENGINE_BIN")


@pytest.fixture(scope="session")
def models() -> pathlib.Path:
    return pathlib.Path(_env("CS_TEST_MODELS"))


@pytest.fixture
def spawn(engine_bin):
    """spawn(*args) starts an engine; every engine is killed at teardown."""
    started: list[Engine] = []

    def make(*args: str, env: dict | None = None) -> Engine:
        e = Engine(engine_bin, *args, env=env)
        started.append(e)
        return e

    yield make
    for e in started:
        e.close()
