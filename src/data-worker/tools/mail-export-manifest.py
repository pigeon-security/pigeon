#!/usr/bin/env python3
"""Prepare a private Data bucket manifest from a directory of Inbox-only EML files."""

import argparse
import hashlib
import json
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inbox", type=Path)
    inbox = parser.parse_args().inbox.resolve(strict=True)
    files = sorted(
        (entry.relative_to(inbox).as_posix(), entry)
        for entry in inbox.rglob("*")
        if entry.is_file() and entry.suffix.lower() == ".eml"
    )
    if not files:
        parser.error("the directory contains no EML files")
    temporary = inbox / "manifest.jsonl.tmp"
    with temporary.open("x", encoding="utf-8", newline="\n") as manifest:
        try:
            for name, entry in files:
                if (
                    not 1 <= len(name) <= 512
                    or not all(" " <= char <= "~" for char in name)
                    or "\\" in name
                    or entry.resolve().relative_to(inbox).as_posix() != name
                ):
                    parser.error(f"unsupported EML path: {name}")
                digest = hashlib.sha256()
                with entry.open("rb") as raw:
                    for chunk in iter(lambda: raw.read(1024 * 1024), b""):
                        digest.update(chunk)
                manifest.write(json.dumps({"file": name, "sha256": digest.hexdigest()}) + "\n")
        except BaseException:
            temporary.unlink()
            raise
    temporary.replace(inbox / "manifest.jsonl")
    print(f"Prepared manifest.jsonl for {len(files)} messages")


if __name__ == "__main__":
    main()
