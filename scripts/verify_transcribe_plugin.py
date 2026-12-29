#!/usr/bin/env python3
"""Verify a built libminutes_transcribe plugin meets RFC 0010 ABI, isolation,
portability, and safety invariants before shipping.

Run this from outside the build tree (for example `/tmp`) with LD_LIBRARY_PATH
and DYLD_LIBRARY_PATH unset so the plugin cannot accidentally pass by finding
libraries in the build directory.
"""

from __future__ import annotations

import argparse
import ctypes
import glob
import json
import platform
import re
import shutil
import subprocess
import sys
from pathlib import Path

HOST_SOURCE = Path(__file__).resolve().parent.parent / "crates/core/src/transcribe_plugin.rs"

FORBIDDEN_EXPORT_PREFIXES = ("ggml_", "_ggml_", "transcribe_", "_transcribe_")
FORBIDDEN_DEBUG_MARKER = b"TRANSCRIBE_DUMP_DIR"
FORBIDDEN_WINDOWS_DEBUG_CRTS = (
    "vcruntime140d.dll",
    "vcruntime140_1d.dll",
    "msvcp140d.dll",
    "msvcp140_1d.dll",
    "ucrtbased.dll",
)
REQUIRED_WINDOWS_DYNAMIC_CRTS = (
    "vcruntime140.dll",
    "vcruntime140_1.dll",
    "ucrtbase.dll",
)
# Matches AT&T (`%zmm0`, `{%k1}`), Intel (`zmm0`, `{k1}`), AVX-512VL/BW/DQ/CD
# narrow-register mnemonics (such as `vpternlogd` on `ymm`), opmask k-register
# instructions, and AMX tile instructions (Astra P2 #19 / P2 #20).
AVX512_OR_AMX_RE = re.compile(
    r"(?:"
    r"%?zmm\d+\b"
    r"|\{%?k[1-7]\}"
    r"|\b(?:vpternlog[dq]|vpermt2[bwdqpspd]|vpermi2[bwdqpspd]|vcompress[bwdqpspd]|vexpand[bwdqpspd]|vscatter\w+|vpmovm2[bwdq]|vpmov[bwdq]2m|vpconflict[dq]|valign[dq]|vdbpsadbw|vpopcnt[bwdq]|vpdpbusd|vpdpwssd|vcvtne2ps2bf16|vcvtneps2bf16|vdpbf16ps)\b"
    r"|\bk(?:mov|add|and|andn|or|xor|xnor|not|shiftl|shiftr|test|ortest)[bwdq]\b"
    r"|\b(?:tileloadd|tileloaddt1|tilestored|tilerelease|tilezero|ldtilecfg|sttilecfg|tdpbf16ps|tdpbssd|tdpbsud|tdpbusd|tdpbuud)\b"
    r")",
    re.IGNORECASE,
)


def host_abi_version(source: str) -> int:
    match = re.search(r"pub\s+const\s+EXPECTED_ABI_VERSION:\s*u32\s*=\s*(\d+)\s*;", source)
    if match is None:
        raise SystemExit(
            f"could not find EXPECTED_ABI_VERSION in {HOST_SOURCE}; "
            "this check derives it from the host and cannot guess"
        )
    return int(match.group(1))


def host_required_symbols(source: str) -> list[str]:
    symbols = re.findall(r'\.get(?:::<[^>]+>)?\(b"([A-Za-z0-9_]+)\\0"\)', source)
    if not symbols:
        raise SystemExit(
            f"found no resolved symbols in {HOST_SOURCE}; refusing to pass on an empty check"
        )
    return list(dict.fromkeys(symbols))


def check_no_debug_dump_string(raw: bytes, label: str) -> list[str]:
    if FORBIDDEN_DEBUG_MARKER in raw:
        return [
            f"{label} still contains {FORBIDDEN_DEBUG_MARKER.decode('ascii')}; "
            "upstream transcribe-debug.cpp was linked instead of the no-op shim"
        ]
    return []


def check_exported_symbol_names(symbols: list[str], label: str) -> list[str]:
    leaked = sorted(
        sym for sym in symbols if sym.startswith(FORBIDDEN_EXPORT_PREFIXES)
    )
    if leaked:
        preview = ", ".join(leaked[:10])
        return [
            f"{label} exports {len(leaked)} forbidden ggml/transcribe symbol(s) "
            f"(first: {preview}); host whisper-rs symbol isolation is broken"
        ]
    return []


def parse_macos_minos(otool_l_output: str) -> tuple[int, ...] | None:
    match = re.search(r"\bminos\s+(\d+(?:\.\d+)*)\b", otool_l_output)
    if match:
        return tuple(int(part) for part in match.group(1).split("."))
    match = re.search(
        r"LC_VERSION_MIN_MACOSX[\s\S]*?\bversion\s+(\d+(?:\.\d+)*)\b",
        otool_l_output,
    )
    if match:
        return tuple(int(part) for part in match.group(1).split("."))
    return None


def parse_macos_otool_deps(otool_big_l_output: str) -> list[str]:
    deps: list[str] = []
    for line in otool_big_l_output.splitlines()[1:]:
        stripped = line.strip()
        if not stripped:
            continue
        dep = stripped.split(" ", 1)[0]
        deps.append(dep)
    return deps


def check_macos_deps_and_minos(
    otool_deps_output: str,
    otool_load_output: str,
    nm_output: str,
    label: str,
    max_minos: tuple[int, ...] = (11, 0),
) -> list[str]:
    failures: list[str] = []
    deps = parse_macos_otool_deps(otool_deps_output)
    bad_deps = [
        dep
        for dep in deps
        if not (
            dep.startswith("/System/Library/")
            or dep.startswith("/usr/lib/")
            or dep.endswith("/libminutes_transcribe.dylib")
            or dep == "@rpath/libminutes_transcribe.dylib"
            or dep == "libminutes_transcribe.dylib"
        )
    ]
    if bad_deps:
        failures.append(
            f"{label} links non-system shared library dependencies: {', '.join(bad_deps)}"
        )

    minos = parse_macos_minos(otool_load_output)
    if minos is None:
        failures.append(f"{label} has no parseable macOS minos load command")
    elif minos > max_minos:
        failures.append(
            f"{label} has macOS minos {'.'.join(map(str, minos))}, exceeding "
            f"{'.'.join(map(str, max_minos))}"
        )

    exported = [
        line.split()[-1]
        for line in nm_output.splitlines()
        if line.strip() and len(line.split()) >= 3
    ]
    failures.extend(check_exported_symbol_names(exported, label))
    return failures


def check_disassembly_ceiling(disasm_output: str, label: str) -> list[str]:
    bad_lines: list[str] = []
    for line in disasm_output.splitlines():
        if AVX512_OR_AMX_RE.search(line):
            bad_lines.append(line.strip())
            if len(bad_lines) >= 5:
                break
    if bad_lines:
        return [
            f"{label} contains AVX-512/AMX instructions beyond the portable AVX2 baseline: "
            + "; ".join(bad_lines)
        ]
    return []


def check_linux_symbols_and_disasm(
    nm_defined_output: str,
    readelf_dynamic_output: str,
    disasm_output: str | None,
    label: str,
    nm_undefined_output: str = "",
) -> list[str]:
    failures: list[str] = []
    exported = [
        line.split()[-1]
        for line in nm_defined_output.splitlines()
        if line.strip() and len(line.split()) >= 3
    ]
    failures.extend(check_exported_symbol_names(exported, label))

    undefined = [
        line.split()[-1].split("@", 1)[0]
        for line in nm_undefined_output.splitlines()
        if line.strip() and len(line.split()) >= 2
    ]
    leaked_undef = sorted(
        sym for sym in undefined if sym.startswith(FORBIDDEN_EXPORT_PREFIXES)
    )
    if leaked_undef:
        preview = ", ".join(leaked_undef[:10])
        failures.append(
            f"{label} has {len(leaked_undef)} unresolved dynamic ggml/transcribe symbol(s) "
            f"(first: {preview}); plugin must statically link ggml/transcribe"
        )

    for match in re.finditer(
        r"\(NEEDED\)\s+Shared library:\s+\[([^\]]+)\]", readelf_dynamic_output
    ):
        needed = match.group(1)
        if re.search(r"(?:^|/)(?:lib)?(?:ggml|transcribe)", needed, re.IGNORECASE):
            failures.append(
                f"{label} dynamically depends on {needed}; the plugin must statically link ggml/transcribe"
            )

    for match in re.finditer(
        r"\((?:RPATH|RUNPATH)\)\s+Library (?:rpath|runpath):\s+\[([^\]]+)\]",
        readelf_dynamic_output,
    ):
        rpath = match.group(1)
        entries = [entry for entry in rpath.split(":") if entry]
        bad_entries = [
            entry
            for entry in entries
            if not (entry == "$ORIGIN" or entry.startswith("$ORIGIN/"))
        ]
        if bad_entries:
            failures.append(
                f"{label} embeds non-$ORIGIN RPATH/RUNPATH entries: {', '.join(bad_entries)}"
            )

    if disasm_output is not None:
        failures.extend(check_disassembly_ceiling(disasm_output, label))
    return failures


def check_windows_dumpbin(
    exports_output: str,
    dependents_output: str,
    label: str,
    disasm_output: str | None = None,
) -> list[str]:
    failures: list[str] = []
    exported: list[str] = []
    for line in exports_output.splitlines():
        match = re.match(r"^\s*\d+\s+[0-9A-Fa-f]+\s+[0-9A-Fa-f]+\s+(\S+)", line)
        if match:
            exported.append(match.group(1))
    failures.extend(check_exported_symbol_names(exported, label))

    deps = [
        match.group(1)
        for line in dependents_output.splitlines()
        if (match := re.match(r"^\s+(\S+\.dll)\s*$", line, re.IGNORECASE))
    ]
    lower_deps = {dep.lower() for dep in deps}
    for dep in deps:
        lower = dep.lower()
        if lower in FORBIDDEN_WINDOWS_DEBUG_CRTS:
            failures.append(
                f"{label} links debug Windows CRT {dep}; release builds must use /MD"
            )
        if re.match(r"^(?:lib)?(?:ggml|transcribe)", lower):
            failures.append(f"{label} dynamically depends on {dep}")

    has_dynamic_crt = any(
        crt in lower_deps for crt in REQUIRED_WINDOWS_DYNAMIC_CRTS
    ) or any(dep.startswith("api-ms-win-crt-") for dep in lower_deps)
    if not has_dynamic_crt:
        failures.append(
            f"{label} imports no dynamic release MSVC CRT (saw {sorted(lower_deps)}); "
            "native objects may have been compiled with static /MT instead of /MD"
        )

    if disasm_output is not None:
        failures.extend(check_disassembly_ceiling(disasm_output, label))
    return failures


def find_dumpbin() -> str | None:
    on_path = shutil.which("dumpbin")
    if on_path:
        return on_path
    patterns = [
        r"C:\Program Files\Microsoft Visual Studio\*\*\VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe",
        r"C:\Program Files (x86)\Microsoft Visual Studio\*\*\VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe",
    ]
    for pattern in patterns:
        matches = sorted(glob.glob(pattern))
        if matches:
            return matches[-1]
    return None


def verify_platform_binary(plugin: Path, check_avx2: bool) -> list[str]:
    label = str(plugin)
    failures = check_no_debug_dump_string(plugin.read_bytes(), label)

    if sys.platform == "darwin":
        otool_deps = subprocess.run(
            ["otool", "-L", str(plugin)], check=True, capture_output=True, text=True
        ).stdout
        otool_load = subprocess.run(
            ["otool", "-l", str(plugin)], check=True, capture_output=True, text=True
        ).stdout
        nm_out = subprocess.run(
            ["nm", "-gU", str(plugin)], check=True, capture_output=True, text=True
        ).stdout
        failures.extend(check_macos_deps_and_minos(otool_deps, otool_load, nm_out, label))
    elif sys.platform.startswith("linux"):
        nm_def = subprocess.run(
            ["nm", "-D", "--defined-only", str(plugin)],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        nm_undef = subprocess.run(
            ["nm", "-D", "-u", str(plugin)],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        readelf_dyn = subprocess.run(
            ["readelf", "-d", "--wide", str(plugin)],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        disasm_out: str | None = None
        if check_avx2 and platform.machine().lower() in {"x86_64", "amd64"}:
            objdump = shutil.which("objdump")
            if objdump is None:
                failures.append("objdump not found; cannot verify Linux x86_64 AVX2 ceiling")
            else:
                disasm_out = subprocess.run(
                    [objdump, "-d", "--no-show-raw-insn", str(plugin)],
                    check=True,
                    capture_output=True,
                    text=True,
                ).stdout
        failures.extend(
            check_linux_symbols_and_disasm(nm_def, readelf_dyn, disasm_out, label, nm_undef)
        )
    elif sys.platform == "win32":
        dumpbin = find_dumpbin()
        if dumpbin is None:
            failures.append(
                "dumpbin.exe not found; cannot verify Windows exports, CRT imports, and ISA ceiling"
            )
        else:
            exports = subprocess.run(
                [dumpbin, "/exports", str(plugin)], check=True, capture_output=True, text=True
            ).stdout
            dependents = subprocess.run(
                [dumpbin, "/dependents", str(plugin)], check=True, capture_output=True, text=True
            ).stdout
            disasm_out: str | None = None
            if check_avx2 and platform.machine().lower() in {"x86_64", "amd64"}:
                disasm_out = subprocess.run(
                    [dumpbin, "/disasm:nobytes", str(plugin)],
                    check=True,
                    capture_output=True,
                    text=True,
                ).stdout
            failures.extend(check_windows_dumpbin(exports, dependents, label, disasm_out))
    return failures


def verify_runtime_load(plugin: Path, expected_abi: int, required_symbols: list[str]) -> list[str]:
    failures: list[str] = []
    try:
        if hasattr(ctypes, "RTLD_LOCAL"):
            library = ctypes.CDLL(str(plugin), mode=ctypes.RTLD_LOCAL)
        else:
            library = ctypes.CDLL(str(plugin))
    except OSError as error:
        return [f"plugin at {plugin} could not be loaded: {error}"]

    missing = [name for name in required_symbols if not hasattr(library, name)]
    if missing:
        return [
            f"{plugin} loaded but does not export {', '.join(missing)}, which "
            f"{HOST_SOURCE} resolves"
        ]

    abi_fn = library.minutes_transcribe_abi_version
    abi_fn.restype = ctypes.c_uint32
    version = int(abi_fn())
    if version != expected_abi:
        return [f"{plugin} reports ABI {version}, expected {expected_abi}"]

    init_fn = library.minutes_transcribe_init
    init_fn.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_size_t]
    init_fn.restype = ctypes.c_int32

    err_buf = ctypes.create_string_buffer(512)
    rc = int(init_fn(None, err_buf, len(err_buf)))
    if rc != 0:
        return [
            f"minutes_transcribe_init failed with rc={rc}: "
            f"{err_buf.value.decode('utf-8', errors='replace')}"
        ]

    probe_fn = library.minutes_transcribe_probe_json
    probe_fn.argtypes = [ctypes.c_char_p, ctypes.c_size_t]
    probe_fn.restype = ctypes.c_void_p

    free_fn = library.minutes_transcribe_free_string
    free_fn.argtypes = [ctypes.c_void_p]
    free_fn.restype = None

    err_buf = ctypes.create_string_buffer(512)
    raw_ptr = probe_fn(err_buf, len(err_buf))
    if not raw_ptr:
        return [
            "minutes_transcribe_probe_json returned NULL: "
            f"{err_buf.value.decode('utf-8', errors='replace')}"
        ]

    try:
        payload_bytes = ctypes.string_at(raw_ptr)
    finally:
        free_fn(ctypes.c_void_p(raw_ptr))

    try:
        probe = json.loads(payload_bytes.decode("utf-8"))
    except Exception as error:
        return [f"minutes_transcribe_probe_json returned invalid JSON: {error}"]

    if probe.get("abi_version") != expected_abi:
        failures.append(f"probe abi_version={probe.get('abi_version')} != {expected_abi}")
    if probe.get("debug_dump_neutralized") is not True:
        failures.append(
            f"probe debug_dump_neutralized={probe.get('debug_dump_neutralized')!r}, expected True"
        )
    devices = probe.get("devices")
    if not isinstance(devices, list) or len(devices) == 0:
        failures.append(f"probe returned no compute devices: {probe!r}")

    if not failures:
        names = [f"{d.get('name')} ({d.get('kind') or d.get('backend')})" for d in devices]
        print(
            f"transcribe plugin verified: {plugin} ABI={version}, "
            f"{len(required_symbols)} symbols, debug_dump_neutralized=true, "
            f"devices={names}"
        )
    return failures


def self_test() -> int:
    source = HOST_SOURCE.read_text(encoding="utf-8")
    assert host_abi_version(source) == 1
    syms = host_required_symbols(source)
    assert "minutes_transcribe_abi_version" in syms and len(syms) >= 9

    assert not check_no_debug_dump_string(b"clean binary", "ok")
    assert check_no_debug_dump_string(b"oops TRANSCRIBE_DUMP_DIR oops", "bad")

    assert not check_exported_symbol_names(["_minutes_transcribe_init"], "ok")
    assert check_exported_symbol_names(["_ggml_init"], "bad")
    assert check_exported_symbol_names(["transcribe_free"], "bad")

    ok_otool = (
        "libminutes_transcribe.dylib:\n"
        "\t@rpath/libminutes_transcribe.dylib (compatibility version 0.0.0)\n"
        "\t/System/Library/Frameworks/Metal.framework/Versions/A/Metal (compatibility version 1.0.0)\n"
        "\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)\n"
    )
    ok_load = "      cmd LC_BUILD_VERSION\n  minos 11.0\n    sdk 26.5\n"
    ok_nm = "0000000000001000 T _minutes_transcribe_abi_version\n"
    assert not check_macos_deps_and_minos(ok_otool, ok_load, ok_nm, "ok.dylib")
    assert check_macos_deps_and_minos(
        ok_otool + "\t@rpath/libggml.dylib (compatibility version 0.0.0)\n",
        ok_load,
        ok_nm,
        "bad_dep.dylib",
    )
    assert check_macos_deps_and_minos(
        ok_otool,
        "      cmd LC_BUILD_VERSION\n  minos 14.0\n",
        ok_nm,
        "bad_minos.dylib",
    )

    assert not check_linux_symbols_and_disasm(
        "0000000000001000 T minutes_transcribe_init\n",
        " 0x0000000000000001 (NEEDED) Shared library: [libc.so.6]\n"
        " 0x000000000000001d (RUNPATH) Library runpath: [$ORIGIN]\n",
        "  1000: vfmadd231ps %ymm0,%ymm1,%ymm2\n",
        "ok.so",
        "                 U malloc@GLIBC_2.2.5\n",
    )
    # Catch AT&T %zmm, AT&T {%k1} narrow AVX-512VL vpternlogd, undefined ggml, and bad RUNPATH.
    assert check_linux_symbols_and_disasm(
        "0000000000001000 T minutes_transcribe_init\n",
        "",
        "  1000: vfmadd231ps %zmm0,%zmm1,%zmm2\n",
        "bad_avx512_zmm.so",
    )
    assert check_linux_symbols_and_disasm(
        "0000000000001000 T minutes_transcribe_init\n",
        "",
        "  1000: vpternlogd $0x96,%ymm0,%ymm1,%ymm2{%k1}\n",
        "bad_avx512vl_att.so",
    )
    assert check_linux_symbols_and_disasm(
        "0000000000001000 T minutes_transcribe_init\n",
        " 0x000000000000001d (RUNPATH) Library runpath: [/workspace/target/release]\n",
        None,
        "bad_runpath.so",
    )
    assert check_linux_symbols_and_disasm(
        "0000000000001000 T minutes_transcribe_init\n",
        "",
        None,
        "bad_undef.so",
        "                 U ggml_time_ms\n",
    )
    assert check_linux_symbols_and_disasm(
        "0000000000001000 T ggml_time_ms\n",
        "",
        None,
        "bad_sym.so",
    )

    assert not check_windows_dumpbin(
        "  1  0 00001000 minutes_transcribe_init\n",
        "    KERNEL32.dll\n    VCRUNTIME140.dll\n",
        "ok.dll",
        "  00001000: vfmadd231ps ymm0,ymm1,ymm2\n",
    )
    # Reject static /MT (KERNEL32 only, no dynamic CRT), debug CRT, ggml export, and AVX-512 disasm.
    assert check_windows_dumpbin(
        "  1  0 00001000 minutes_transcribe_init\n",
        "    KERNEL32.dll\n",
        "static_mt.dll",
    )
    assert check_windows_dumpbin(
        "  1  0 00001000 ggml_init\n",
        "    VCRUNTIME140D.dll\n",
        "bad.dll",
    )
    assert check_windows_dumpbin(
        "  1  0 00001000 minutes_transcribe_init\n",
        "    KERNEL32.dll\n    VCRUNTIME140.dll\n",
        "bad_win_avx512.dll",
        "  00001000: vpternlogd ymm0,ymm1,ymm2,96h\n",
    )

    print("verify_transcribe_plugin self-test passed")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument(
        "--no-avx2-check",
        action="store_true",
        help="Skip x86_64 disassembly AVX-512/AMX instruction scan",
    )
    parser.add_argument("plugin", nargs="?", type=Path)
    args = parser.parse_args(argv[1:])

    if args.self_test:
        return self_test()
    if args.plugin is None:
        parser.error("path to plugin is required unless --self-test is set")

    if not HOST_SOURCE.is_file():
        print(f"{HOST_SOURCE} not found", file=sys.stderr)
        return 2
    plugin = args.plugin
    if not plugin.is_file():
        print(f"plugin not found at {plugin}", file=sys.stderr)
        return 1

    source = HOST_SOURCE.read_text(encoding="utf-8")
    expected_abi = host_abi_version(source)
    required_symbols = host_required_symbols(source)

    failures = verify_platform_binary(plugin, check_avx2=not args.no_avx2_check)
    failures.extend(verify_runtime_load(plugin, expected_abi, required_symbols))

    if failures:
        for failure in failures:
            print(f"ERROR: {failure}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
