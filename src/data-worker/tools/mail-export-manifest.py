#!/usr/bin/env python3
"""Prepare a private Data bucket manifest from a directory of EML files arranged by mailbox."""

import argparse
import hashlib
import json
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("export", type=Path)
    export = parser.parse_args().export.resolve(strict=True)
    files = sorted(
        (entry.relative_to(export).as_posix(), entry)
        for entry in export.rglob("*")
        if entry.is_file() and entry.suffix.lower() == ".eml"
    )
    if not files:
        parser.error("the directory contains no EML files")
    temporary = export / "manifest.jsonl.tmp"
    with temporary.open("x", encoding="utf-8", newline="\n") as manifest:
        try:
            for name, entry in files:
                mailbox = name.rpartition("/")[0] or "INBOX"
                if (
                    not 1 <= len(name.encode("utf-8")) <= 512
                    or any(ord(char) < 32 or 127 <= ord(char) <= 159 for char in name)
                    or "\\" in name
                    or entry.resolve().relative_to(export).as_posix() != name
                ):
                    parser.error(f"unsupported EML path: {name}")
                digest = hashlib.sha256()
                with entry.open("rb") as raw:
                    for chunk in iter(lambda: raw.read(1024 * 1024), b""):
                        digest.update(chunk)
                manifest.write(json.dumps({
                    "file": name, "sha256": digest.hexdigest(), "mailbox": mailbox
                }) + "\n")
        except BaseException:
            temporary.unlink()
            raise
    temporary.replace(export / "manifest.jsonl")
    print(f"Prepared manifest.jsonl for {len(files)} messages")


if __name__ == "__main__":
    main()
