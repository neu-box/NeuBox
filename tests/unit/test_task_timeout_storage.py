"""Timeout metadata persistence and schema upgrade."""

from __future__ import annotations

import os
import pwd
import sqlite3

import pytest

from neu_box.migrations.engine import migrate_database
from neu_box.scheduling import tasks as task_shape
from neu_box.storage import (
    Database,
    MIGRATIONS_PACKAGE,
    REQUIRED_COLUMNS,
    REQUIRED_INDEXES,
)


def _user() -> str:
    return pwd.getpwuid(os.getuid()).pw_name


def _db(tmp_path):
    path = tmp_path / 'worker.db'
    migrate_database(path, MIGRATIONS_PACKAGE, REQUIRED_COLUMNS,
                     REQUIRED_INDEXES)
    return Database(str(path)), path


def test_timeout_roundtrip_and_execution_deadline(tmp_path):
    db, _path = _db(tmp_path)
    db.insert_task('timed', _user(), 'sleep 60', timeout_seconds=90)
    db.insert_task('legacy', _user(), 'echo legacy')

    timed = db.get_task('timed')
    legacy = db.get_task('legacy')
    assert timed['timeout_seconds'] == 90.0
    assert timed['effective_timeout_seconds'] == 90.0
    assert legacy['timeout_seconds'] is None
    assert legacy['effective_timeout_seconds'] is None
    assert task_shape.public(timed)['timeout_seconds'] == 90.0
    assert task_shape.public(timed)['effective_timeout_seconds'] == 90.0
    assert task_shape.public(legacy)['timeout_seconds'] is None

    db.update_task_execution_start('timed', 1000.0, 1090.0)
    started = db.get_task('timed')
    assert started['execution_started_at'] == 1000.0
    assert started['deadline_at'] == 1090.0
    # Existing dispatch-time field keeps its old meaning.
    assert started['started_at'] is None


@pytest.mark.parametrize('bad', [True, 0, -1, 0.0, float('nan'), float('inf')])
def test_storage_rejects_invalid_timeout(tmp_path, bad):
    db, _path = _db(tmp_path)
    with pytest.raises(ValueError):
        db.insert_task('bad', _user(), 'true', timeout_seconds=bad)


def test_upgrade_from_schema_8_adds_optional_timeout_columns(tmp_path):
    path = tmp_path / 'worker.db'
    migrate_database(path, MIGRATIONS_PACKAGE, REQUIRED_COLUMNS,
                     REQUIRED_INDEXES)
    with sqlite3.connect(path) as connection:
        connection.execute('ALTER TABLE tasks DROP COLUMN timeout_seconds')
        connection.execute('ALTER TABLE tasks DROP COLUMN effective_timeout_seconds')
        connection.execute('ALTER TABLE tasks DROP COLUMN execution_started_at')
        connection.execute('ALTER TABLE tasks DROP COLUMN deadline_at')
        connection.execute('ALTER TABLE tasks DROP COLUMN timeout_metadata_version')
        connection.execute(
            'DELETE FROM schema_migrations WHERE version=9')
        connection.execute(
            'INSERT INTO tasks (task_id, user_id, command) VALUES (?, ?, ?)',
            ('old-task', _user(), 'echo old'),
        )

    migrate_database(path, MIGRATIONS_PACKAGE, REQUIRED_COLUMNS,
                     REQUIRED_INDEXES)
    restored = Database(str(path)).get_task('old-task')
    assert restored['command'] == 'echo old'
    assert restored['timeout_seconds'] is None
    assert restored['effective_timeout_seconds'] is None
    assert restored['execution_started_at'] is None
    assert restored['deadline_at'] is None
    assert restored['timeout_metadata_version'] == 0
