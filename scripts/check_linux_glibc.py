#!/usr/bin/env python3
"""Reject Linux release images requiring newer glibc/libstdc++ than Debian 12."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

# Debian 12 (bookworm) ships glibc 2.36 and GCC 12's libstdc++6
# (GLIBCXX_3.4.30 / CXXABI_1.3.13). Any C or C++ release image (including
# libminutes_transcribe.so) must stay at or below these floors.
ABI_FLOORS: dict[str, tuple[int, ...]] = {
    "GLIBC": (2, 36),
    "GLIBCXX": (3, 4, 30),
    "CXXABI": (1, 3, 13),
}


def format_version(version: tuple[int, ...]) -> str | None:
    return ".".join(map(str, version)) if version else None


def check_version_info(image_label: str, readelf_stdout: str) -> dict[str, object]:
    results: dict[str, tuple[int, ...]] = {}
    accepted = True
    for prefix, maximum in ABI_FLOORS.items():
        versions = {
            tuple(map(int, version.split(".")))
            for version in re.findall(rf"\b{prefix}_(\d+(?:\.\d+)+)\b", readelf_stdout)
        }
        newest = max(versions, default=())
        results[prefix] = newest
        if newest and newest > maximum:
            accepted = False

    return {
        "image": image_label,
        "maximum_allowed": format_version(ABI_FLOORS["GLIBC"]),
        "maximum_required": format_version(results["GLIBC"]),
        "glibcxx_maximum_allowed": format_version(ABI_FLOORS["GLIBCXX"]),
        "glibcxx_maximum_required": format_version(results["GLIBCXX"]),
        "cxxabi_maximum_allowed": format_version(ABI_FLOORS["CXXABI"]),
        "cxxabi_maximum_required": format_version(results["CXXABI"]),
        "accepted": accepted,
    }


def self_test() -> int:
    ok_sample = """
      0x0020:   Name: GLIBC_2.36  Flags: none  Version: 4
      0x0040:   Name: GLIBCXX_3.4.30  Flags: none  Version: 5
      0x0060:   Name: CXXABI_1.3.13  Flags: none  Version: 6
    """
    assert check_version_info("ok.so", ok_sample)["accepted"] is True

    bad_glibc = "Name: GLIBC_2.38  Flags: none"
    r_glibc = check_version_info("bad_glibc.so", bad_glibc)
    assert r_glibc["accepted"] is False and r_glibc["maximum_required"] == "2.38"

    bad_glibcxx = "Name: GLIBC_2.36\nName: GLIBCXX_3.4.32\nName: CXXABI_1.3.13"
    r_glibcxx = check_version_info("bad_glibcxx.so", bad_glibcxx)
    assert (
        r_glibcxx["accepted"] is False
        and r_glibcxx["glibcxx_maximum_required"] == "3.4.32"
    )

    bad_cxxabi = "Name: GLIBC_2.36\nName: GLIBCXX_3.4.30\nName: CXXABI_1.3.15"
    r_cxxabi = check_version_info("bad_cxxabi.so", bad_cxxabi)
    assert (
        r_cxxabi["accepted"] is False
        and r_cxxabi["cxxabi_maximum_required"] == "1.3.15"
    )

    print("check_linux_glibc self-test passed")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("images", nargs="*", type=Path)
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.images:
        parser.error("at least one image path is required unless --self-test is set")

    failed = False
    for image in args.images:
        result = subprocess.run(
            ["readelf", "--version-info", "--wide", str(image)],
            check=True,
            capture_output=True,
            text=True,
        )
        record = check_version_info(str(image), result.stdout)
        failed = failed or not bool(record["accepted"])
        print(json.dumps(record))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
