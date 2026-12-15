"""Cross-language regressions for the in-process scheduler."""

import sys

import pytest

from neu_box.scheduling import _native, selection
from neu_box.scheduling.window import TrialWindow


def test_empty_discovery_does_not_predict_release_of_explicit_device():
    policy = TrialWindow()
    head = {'task_id': 'head', 'device_ids': ['234:7']}
    short = {'task_id': 'short', 'device_num': 1, 'timeout_seconds': 60}
    pending = [('task', head), ('task', short)]
    running = [{
        'devices': ['234:7'], 'timeout_seconds': 120, '_execution_started_mono': 0,
    }]
    # Only the free snapshot is available. A bounded job may backfill,
    # but there is no proof the requested card will become available.
    first = policy.observe(pending, running, ['234:1'], [], now=1)
    assert first.mode == 'speculative'
    assert first.dispatch == ('task', 'short')
    second = policy.observe(pending, running, ['234:1'], ['234:1', '234:7'], now=2)
    assert second.mode == 'known'
    assert second.protected_time == 150
    assert second.deadline is None


def test_known_deadline_needs_no_vendor_probe(monkeypatch):
    def fail_probe(*args):
        pytest.fail('window eligibility does not depend on NUMA topology')

    monkeypatch.setattr(selection, '_topology', fail_probe)
    result = TrialWindow().observe(
        [('task', {'task_id': 'first', 'device_num': 2}),
         ('task', {'task_id': 'later', 'device_num': 1, 'timeout_seconds': 10})],
        [{'devices': ['195:0'], '_execution_started_mono': 0, 'timeout_seconds': 11}],
        ['195:1'], ['195:0', '195:1'], now=1,
    )
    assert result.mode == 'known'
    assert result.dispatch == ('task', 'later')


def test_relative_extraction_path_is_rejected(monkeypatch):
    monkeypatch.setattr(sys, '_MEIPASS', 'untrusted', raising=False)
    with pytest.raises(OSError, match='absolute'):
        _native._resolve_library_path()


def test_malformed_column_lengths_are_rejected_before_ffi(monkeypatch):
    monkeypatch.setattr(_native, 'library', lambda: pytest.fail('unexpected FFI call'))
    with pytest.raises(ValueError):
        _native.select_devices([], 1, [0, 1], [0], [0, 1], 2)
