#!/usr/bin/env python3
"""Build Configuration Storage for Windows x64 and run its public C fixtures."""

import subprocess
from pathlib import Path

from sdk_tooling import artifacts, c_compiler, windows
from sdk_tooling.adapters import support_inputs
from sdk_tooling.c_headers import prepare_generated
from sdk_tooling.native_plan import ffi_product
from sdk_tooling.windows_delivery import (
    TARGET,
    acceptance_source,
    locked_fetch_args,
    stage_verified_library,
)
from sdk_tooling.workspaces import temporary_workspace

ROOT = Path(__file__).resolve().parents[1]


def configure_sqlite(environment):
    target_flags = {"cflags_x86_64-pc-windows-msvc", "cflags_x86_64_pc_windows_msvc"}
    env = {key: value for key, value in environment.items() if key.lower() not in target_flags}
    # Build the bundled SQLite C code against the same static CRT as Rust.
    env.update(CFLAGS_x86_64_pc_windows_msvc="/MT", LIBSQLITE3_SYS_USE_PKG_CONFIG="0")
    return env


def run_c_fixtures(candidate, native, import_library, tools, env):
    for name, source in (
        ("abi", native.ffi / "tests/c/abi.c"),
        ("c-consumer", ROOT / "fixtures/consumers/c/main.c"),
    ):
        executable = candidate / (name + ".exe")
        c_compiler.compile_c(
            source,
            output=executable,
            compiler=[tools / "cl.exe"],
            env=env,
            cwd=candidate,
            style="msvc",
            standard="c17",
            flags=("/MT", "/D_CRT_SECURE_NO_WARNINGS"),
            include_dirs=[candidate],
            libraries=[import_library],
        )
        windows.require_pe_machine(executable, "x64")
        with temporary_workspace(candidate, prefix=f"{name}-") as work:
            store_argument = work / "store" if name == "abi" else work
            subprocess.run((executable, store_argument), cwd=work, env=env, check=True)


def main():
    before = acceptance_source(ROOT, match_actions=True), support_inputs(ROOT)
    host = windows.host_architecture()
    env, tools = windows.native_msvc_environment(host, target_architecture="x64")
    env = configure_sqlite(env)
    subprocess.run(locked_fetch_args(), cwd=ROOT, env=env, check=True)
    prepare_generated(ROOT, env=env)
    native = ffi_product(ROOT)
    built = windows.build_library(native, env, tools, "x64", native_host=host)
    output_dir = ROOT / ".native-build"
    with temporary_workspace(built.parent, prefix="win-x64-candidate-") as candidate:
        with artifacts.build_lock(output_dir):
            verified, receipt = windows.verify_artifact(native, "x64", environment=env)
            toolchain = {"backend": "msvc", "host": windows.MSVC_TARGETS[host], "target": TARGET}
            if verified != built or receipt.get("toolchain") != toolchain:
                raise ValueError("Windows x64 library differs from the selected host build")
            library, import_library = stage_verified_library(native, built, candidate, receipt)
            (header,) = native.headers
            header_digest = receipt["inputs"][header.relative_to(ROOT).as_posix()]
            installed_header = artifacts.stage_native(
                header, candidate / header.name, expected_sha256=header_digest
            )
        run_c_fixtures(candidate, native, import_library, tools, env)
        expected = {
            library.name: receipt["outputs"][library.name],
            import_library.name: receipt["outputs"][import_library.name],
            installed_header.name: header_digest,
        }
        if artifacts.hashes((library, import_library, installed_header), candidate) != expected:
            raise ValueError("The staged native inputs changed during C acceptance")
    if (acceptance_source(ROOT, match_actions=True), support_inputs(ROOT)) != before:
        raise ValueError("SDK inputs changed during Windows acceptance")
    print(f"Windows x64 static-CRT C acceptance passed on {host}.")


if __name__ == "__main__":
    main()
