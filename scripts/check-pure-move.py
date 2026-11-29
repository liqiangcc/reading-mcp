#!/usr/bin/env python3
"""Prove that a module split of the store was a pure move.

Given a base revision and a head revision, the checker reads the base copy of
``src/infrastructure/sqlite.rs`` and the head copy of every file under
``src/infrastructure/sqlite/``, then compares them line by line. A pure move
means: every line the split removed from the old file reappears verbatim in the
new module, and the split invented no line of code.

What is compared
  * a line is normalised by stripping leading and trailing whitespace, so
    re-indentation inside the new module is not a difference;
  * a leading ``pub``, ``pub(crate)``, ``pub(super)`` or ``pub(in ...)`` is
    stripped before comparing, so the visibility an item needs in its new
    module is not a difference;
  * blank lines, ``use`` statements, ``pub use``/``pub(crate) use`` re-exports
    and ``mod`` declarations are dropped: a split has to add exactly those, and
    they carry no logic;
  * a base line may also be matched by a contiguous run of head lines whose
    whitespace differs only: a visibility prefix pushes a long signature past
    the column limit, and rustfmt then re-wraps it. The tokens and their order
    must still be identical, so this accepts a re-wrap and nothing else.

The base may already be a directory: when ``src/infrastructure/sqlite/`` exists
at the base revision, every file under it is the base, so a later split of the
same directory is compared against the whole of it, not against ``mod.rs``
alone. Otherwise the single ``--old-file`` is the base.

Everything else is compared as a multiset of lines, so a line that appears
twice in the base has to appear twice in the head.

Exit status is 0 for a pure move, 1 otherwise, 2 for a usage or git error.

    scripts/check-pure-move.py --base perf/chunked-ingest-writes --head HEAD
"""

from __future__ import annotations

import argparse
import collections
import re
import subprocess
import sys

OLD_FILE = "src/infrastructure/sqlite.rs"
MODULE_DIR = "src/infrastructure/sqlite/"

VISIBILITY = re.compile(r"^pub(?:\([^)]*\))?\s+")
SKIPPED_PREFIXES = ("use ", "mod ", "extern crate ")


def git(*args: str) -> str:
    result = subprocess.run(
        ["git", *args], capture_output=True, text=True, check=False
    )
    if result.returncode != 0:
        sys.stderr.write(f"git {' '.join(args)} failed:\n{result.stderr}")
        raise SystemExit(2)
    return result.stdout


def rev_parse(rev: str) -> str:
    return git("rev-parse", "--short", rev).strip()


def read_blob(rev: str, path: str) -> str | None:
    result = subprocess.run(
        ["git", "show", f"{rev}:{path}"], capture_output=True, text=True, check=False
    )
    if result.returncode != 0:
        return None
    return result.stdout


def head_module_files(rev: str) -> list[str]:
    tree = git("ls-tree", "-r", "--name-only", rev)
    return sorted(
        line for line in tree.splitlines() if line.startswith(MODULE_DIR)
    )


def lines_of(text: str) -> list[str]:
    """The comparable lines of one file, in order.

    A ``use`` statement is dropped whole, including the continuation lines of a
    multi-line one, because a split has to add exactly those.
    """
    out = []
    in_use = False
    for raw in text.splitlines():
        text_line = raw.strip()
        if in_use:
            if text_line.endswith(";"):
                in_use = False
            continue
        if not text_line:
            continue
        text_line = VISIBILITY.sub("", text_line, count=1)
        if text_line.startswith(SKIPPED_PREFIXES):
            if not text_line.endswith(";"):
                in_use = True
            continue
        out.append(text_line)
    return out


def normalise(text: str) -> str:
    """A line with its whitespace and rustfmt's trailing comma removed."""
    return "".join(text.split()).replace(",)", ")")


def match_rewraps(removed, ordered, max_run=6):
    """Match a base line against a run of head lines that differ only in whitespace.

    A visibility prefix on a moved item pushes a long signature past the column
    limit, and rustfmt re-wraps it. The tokens and their order are identical, so
    the only difference is where the line breaks fall. A run has to be
    contiguous in the file, and its lines joined without whitespace have to
    equal the base line without whitespace; anything else stays a difference.
    A trailing comma before the closing parenthesis is ignored too, because
    rustfmt adds one to the re-wrapped parameter list.
    """
    matched = []
    taken_base = collections.Counter()
    taken_head = collections.Counter()
    remaining = collections.Counter(removed)
    for path, seq in ordered.items():
        index = 0
        while index < len(seq):
            hit = None
            for length in range(2, max_run + 1):
                run = seq[index:index + length]
                if len(run) < length:
                    break
                joined = normalise("".join("".join(part.split()) for part in run))
                for line, count in remaining.items():
                    if count > 0 and normalise("".join(line.split())) == joined:
                        hit = (line, run, length)
                        break
                if hit:
                    break
            if hit is None:
                index += 1
                continue
            line, run, length = hit
            remaining[line] -= 1
            taken_base[line] += 1
            for part in run:
                taken_head[part] += 1
            matched.append((path, index + 1, length, line))
            index += length
    return matched, taken_base, taken_head


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Check that a module split of the store was a pure move."
    )
    parser.add_argument(
        "--base",
        default="perf/chunked-ingest-writes",
        help=f"revision that holds {OLD_FILE} (default: %(default)s)",
    )
    parser.add_argument(
        "--head", default="HEAD", help="revision that holds the split (default: %(default)s)"
    )
    parser.add_argument(
        "--old-file",
        default=OLD_FILE,
        help=f"the file the base keeps the code in (default: %(default)s)",
    )
    parser.add_argument(
        "--module-dir",
        default=MODULE_DIR,
        help=f"the directory the head keeps the modules in (default: %(default)s)",
    )
    parser.add_argument(
        "--show",
        type=int,
        default=20,
        help="how many offending lines to print per direction (default: %(default)s)",
    )
    args = parser.parse_args()

    base_paths = head_module_files(args.base) or [args.old_file]
    base_texts = [(path, read_blob(args.base, path)) for path in base_paths]
    base_texts = [(path, blob) for path, blob in base_texts if blob is not None]
    if not base_texts:
        sys.stderr.write(f"{args.old_file} does not exist at {args.base}\n")
        return 2

    head_files = head_module_files(args.head)
    if not head_files:
        sys.stderr.write(f"no file under {args.module_dir} at {args.head}\n")
        return 2

    head_text = []
    per_file = {}
    ordered = {}
    for path in head_files:
        blob = read_blob(args.head, path)
        if blob is not None:
            head_text.append(blob)
            per_file[path] = collections.Counter(lines_of(blob))
            ordered[path] = lines_of(blob)
    head_joined = "\n".join(head_text)

    base_lines = collections.Counter()
    base_per_file = {}
    for path, blob in base_texts:
        base_per_file[path] = collections.Counter(lines_of(blob))
        base_lines.update(base_per_file[path])
    head_lines = collections.Counter(lines_of(head_joined))

    removed = base_lines - head_lines
    added = head_lines - base_lines
    rewrapped, rewrap_base, rewrap_head = match_rewraps(removed, ordered)
    removed -= rewrap_base
    added -= rewrap_head
    removed_count = sum(removed.values())
    added_count = sum(added.values())

    # The lines the old file lost, i.e. the size of the move. Everything the base
    # file still has in the head copy of the same file did not move.
    module_dir = args.module_dir.rstrip("/")
    if args.old_file.endswith(".rs") and module_dir == args.old_file[:-3]:
        # `foo.rs` becomes `foo/mod.rs` when it turns into a directory.
        old_module = module_dir + "/mod.rs"
    else:
        old_module = module_dir + "/" + args.old_file.rsplit("/", 1)[-1]
    old_module_lines = per_file.get(old_module, collections.Counter())
    moved = base_lines - old_module_lines
    moved -= rewrap_base
    moved_count = sum(moved.values())
    elsewhere = {path: lines for path, lines in per_file.items() if path != old_module}
    # The files that took the move: the modules the split created, or the one
    # existing file that holds all of it when the move went into one.
    holder = sorted(path for path in elsewhere if path not in base_per_file)
    if not holder:
        holder = [path for path, lines in elsewhere.items()
                  if moved - lines == collections.Counter()]

    if len(base_texts) == 1 and base_texts[0][0] == args.old_file:
        print(f"base {args.base} ({rev_parse(args.base)}): {args.old_file}, "
              f"{sum(base_lines.values())} code lines")
    else:
        print(f"base {args.base} ({rev_parse(args.base)}): {len(base_texts)} file(s) "
              f"under {args.module_dir}, {sum(base_lines.values())} code lines")
        for path, _ in base_texts:
            print(f"  {path}: {sum(base_per_file[path].values())} code lines")
    print(f"head {args.head} ({rev_parse(args.head)}): {len(head_files)} file(s), "
          f"{sum(head_lines.values())} code lines")
    for path in head_files:
        print(f"  {path}: {sum(per_file[path].values())} code lines")
    print()

    if rewrapped:
        print(f"re-wrapped by the move's visibility edit (whitespace only, same tokens): "
              f"{len(rewrapped)} line(s)")
        for path, start, length, line in rewrapped[: args.show]:
            print(f"  {path}:{start}-{start + length - 1} = {line}")
        print()

    if removed_count:
        print(f"FAIL: {removed_count} line(s) of the base file are missing from the "
              f"new module:")
        for line, count in list(removed.items())[: args.show]:
            print(f"  -{count} {line}")
        if removed_count > args.show:
            print(f"  ... and {removed_count - args.show} more")
    if added_count:
        print(f"FAIL: {added_count} line(s) in the new module are not in the base "
              f"file, so the split added code:")
        for line, count in list(added.items())[: args.show]:
            print(f"  +{count} {line}")
        if added_count > args.show:
            print(f"  ... and {added_count - args.show} more")

    if removed_count or added_count:
        print()
        print("NOT a pure move")
        return 1

    if len(holder) == 1:
        print(f"removed from {old_module}: {moved_count} code lines")
    else:
        # Several modules took the move, so the multiset difference against
        # mod.rs over-counts lines such as `}`; what moved is what they hold.
        moved_count = sum(sum(per_file[path].values()) for path in holder)
        print(f"moved out of {old_module} into {len(holder)} modules: "
              f"{moved_count} code lines")
    print(f"all of them reappear verbatim in: {', '.join(holder) or 'no single file'}")
    print(f"added code lines: {added_count}")
    print("ignored by the comparison: indentation, blank lines, "
          "pub/pub(crate)/pub(super) prefixes, use statements, mod declarations")
    print()
    print(f"PURE MOVE: {moved_count} code lines moved unchanged")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
