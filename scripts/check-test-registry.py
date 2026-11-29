#!/usr/bin/env python3
"""Fail when a top-level `tests/*.rs` file is registered in no test target.

`Cargo.toml` sets `autotests = false` and declares the integration test targets by
hand: `tests/it.rs`, which holds one `#[path = "<file>.rs"] mod <file>;` line per
test file, plus the few files that keep a `[[test]]` binary of their own. With
autotests off, a new `tests/*.rs` file that is registered nowhere is never
compiled and never run, and nothing else would say so. This script says so.

    python3 scripts/check-test-registry.py

Exit 0 when every top-level test file is registered, 1 otherwise, with one line
per problem. It also fails when a registration points at a file that does not
exist (a typo, or a file that moved), so the registry cannot rot silently.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "Cargo.toml"
TESTS = ROOT / "tests"

# `#[path = "file.rs"]` followed by `mod name;`, at any indentation. Test files are
# expected to declare these at the top level of the registering file; a declaration
# inside an inline `mod { .. }` block would resolve relative to that block and is
# not what this check models, so it would be reported as a registration of the same
# file — add it at the top level instead.
PATH_MOD = re.compile(
    r'#\[path\s*=\s*"([^"]+)"\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;'
)
TEST_BLOCK = re.compile(r"^\[\[test\]\]\s*$", re.MULTILINE)


def test_targets() -> list[tuple[str, str]]:
    """The `[[test]]` entries of the manifest as (name, path)."""
    text = MANIFEST.read_text(encoding="utf-8")
    starts = [match.start() for match in TEST_BLOCK.finditer(text)]
    targets = []
    for index, start in enumerate(starts):
        end = starts[index + 1] if index + 1 < len(starts) else len(text)
        block = text[start:end]
        # A `[[test]]` block ends at the next section header.
        block = block.split("\n[", 1)[0]
        name = re.search(r'^name\s*=\s*"([^"]+)"', block, re.MULTILINE)
        path = re.search(r'^path\s*=\s*"([^"]+)"', block, re.MULTILINE)
        if not name:
            continue
        # Cargo defaults the path of a `[[test]]` to `tests/<name>.rs`.
        targets.append((name.group(1), path.group(1) if path else f"tests/{name.group(1)}.rs"))
    return targets


def main() -> int:
    problems: list[str] = []

    registered: set[str] = set()
    aggregators: set[str] = set()
    for name, path in test_targets():
        target = ROOT / path
        if not target.is_file():
            problems.append(f"Cargo.toml [[test]] {name!r} names {path}, which does not exist")
            continue
        registered.add(path)
        # A registering file (`tests/it.rs`) lists the test files it compiles.
        declarations = list(PATH_MOD.finditer(target.read_text(encoding="utf-8")))
        if declarations:
            aggregators.add(path)
        for match in declarations:
            nested = (target.parent / match.group(1)).resolve()
            try:
                key = nested.relative_to(ROOT).as_posix()
            except ValueError:
                problems.append(f"{path} registers {match.group(1)}, which is outside the repository")
                continue
            if not nested.is_file():
                problems.append(
                    f"{path} registers {key} for mod {match.group(2)}, which does not exist"
                )
                continue
            registered.add(key)

    for test_file in sorted(TESTS.glob("*.rs")):
        key = test_file.relative_to(ROOT).as_posix()
        if key not in registered:
            problems.append(
                f"{key} is registered in no test target: add "
                f'`#[path = "{test_file.name}"] mod {test_file.stem};` to tests/it.rs, '
                f"or a [[test]] entry in Cargo.toml"
            )

    if problems:
        for problem in problems:
            print(f"check-test-registry: {problem}", file=sys.stderr)
        return 1

    top_level = sorted(
        test_file.relative_to(ROOT).as_posix()
        for test_file in TESTS.glob("*.rs")
        if test_file.relative_to(ROOT).as_posix() not in aggregators
    )
    own = {path for _, path in test_targets()}
    own_count = sum(1 for path in top_level if path in own)
    print(
        f"check-test-registry: {len(top_level)} top-level test files registered "
        f"({len(top_level) - own_count} in tests/it.rs, {own_count} with their own [[test]])"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
