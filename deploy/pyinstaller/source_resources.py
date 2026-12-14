"""Source-resource inventory checks for the frozen Worker build.

PyInstaller resolves ``collect_data_files``/``collect_submodules`` against
``sys.path``.  A clean builder image does not install the project and does not
set ``PYTHONPATH``, so the spec must make ``src/`` importable before asking for
the migration resources.  These helpers are deliberately importable without
PyInstaller so the inventory can be regression-tested.
"""

from __future__ import annotations

from pathlib import Path


MIGRATIONS_PACKAGE = "neu_box.migrations"
MIGRATION_SUFFIXES = (".sql", ".py")


def migrations_dir(source_root: Path) -> Path:
    return Path(source_root) / "neu_box" / "migrations"


def expected_migration_resources(source_root: Path) -> list[tuple[Path, str]]:
    """Every resource the frozen Worker needs for schema discovery/migration."""
    directory = migrations_dir(source_root)
    if not directory.is_dir():
        raise SystemExit(f"missing migration package directory: {directory}")
    resources = [
        (path, MIGRATIONS_PACKAGE.replace(".", "/"))
        for path in sorted(directory.iterdir())
        if path.is_file() and path.suffix in MIGRATION_SUFFIXES
    ]
    if not resources:
        raise SystemExit(f"no migration resources found in {directory}")
    return resources


def verify_collected_resources(
    source_root: Path, collected: list[tuple[str, str]],
) -> None:
    """Fail the build when collect_data_files missed a migration resource."""
    expected = {
        path.resolve() for path, _destination in expected_migration_resources(
            source_root,
        )
    }
    observed = {
        Path(path).resolve()
        for path, destination in collected
        if Path(destination).as_posix().endswith(MIGRATIONS_PACKAGE.replace(".", "/"))
        or "/" + MIGRATIONS_PACKAGE.replace(".", "/") + "/" in Path(destination).as_posix()
    }
    missing = sorted(str(path) for path in expected - observed)
    if missing:
        raise SystemExit(
            "frozen Worker would omit migration resources (schema discovery "
            "would fail at runtime): " + ", ".join(missing)
        )


def verify_hidden_imports(
    source_root: Path, hidden_imports: list[str],
) -> None:
    expected = {
        f"{MIGRATIONS_PACKAGE}.{path.stem}"
        for path in migrations_dir(source_root).glob("*.py")
        if path.name != "__init__.py"
    }
    missing = sorted(expected - set(hidden_imports))
    if missing:
        raise SystemExit(
            "frozen Worker would omit migration modules: " + ", ".join(missing)
        )
