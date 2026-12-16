"""Recovery option wire compatibility and negotiation."""

import pytest

from flamepy.core.aio.client import _session_spec, _verify_recovery
from flamepy.core.types import FlameError, SessionAttributes
from flamepy.proto.types_pb2 import Session, SessionSpec


def test_recovery_mode_wire_presence():
    assert SessionAttributes(application="app").recoverable is True
    spec = _session_spec(SessionAttributes(application="app", recoverable=False))
    assert spec.HasField("recoverable")
    assert spec.recoverable is False


@pytest.mark.parametrize("mode", [None, True])
def test_nonrecoverable_requires_explicit_server_confirmation(mode):
    response = Session(spec=SessionSpec(recoverable=mode))
    with pytest.raises(FlameError, match="did not confirm"):
        _verify_recovery(response, False)
    _verify_recovery(response, True)


def test_nonrecoverable_confirmation():
    _verify_recovery(Session(spec=SessionSpec(recoverable=False)), False)
