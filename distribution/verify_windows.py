#!/usr/bin/env python3
"""Verify the x64 ConfigurationStorage library and its independent consumers."""

import argparse
from pathlib import Path

from sdk_tooling.adapters import load, support_inputs
from sdk_tooling.c_headers import prepare_generated
from sdk_tooling.native_plan import ffi_product
from sdk_tooling.nuget import pack_declared
from sdk_tooling.windows_delivery import (
    RID,
    X64Acceptance,
    acceptance_source,
    export_native,
    publish_package_evidence,
)
from sdk_tooling.workspaces import temporary_workspace

from distribution import verify_bindings as bindings

ROOT = Path(__file__).resolve().parents[1]
RECEIPT = "configuration-storage-windows.json"


def configure_sqlite(environment):
    target_flags = {"cflags_x86_64-pc-windows-msvc", "cflags_x86_64_pc_windows_msvc"}
    env = {key: value for key, value in environment.items() if key.lower() not in target_flags}
    # Build the bundled SQLite C code against the same static CRT as Rust.
    env.update(
        CFLAGS_x86_64_pc_windows_msvc="/MT",
        LIBSQLITE3_SYS_USE_PKG_CONFIG="0",
    )
    return env


def run_c_fixtures(candidate, acceptance, native, import_library):
    compiler = load("c_compiler")
    windows = load("windows")
    artifacts = load("artifacts")
    root = acceptance.root
    header = native.ffi / "include/configuration_storage.h"
    installed = artifacts.stage_native(header, candidate / header.name)

    for name, source, include in (
        ("abi", native.ffi / "tests/c/abi.c", header.parent),
        ("c-consumer", root / "fixtures/consumers/c/main.c", installed.parent),
    ):
        executable = candidate / (name + ".exe")
        compiler.compile_c(
            source,
            output=executable,
            compiler=[acceptance.tools / "cl.exe"],
            env=acceptance.env,
            cwd=root,
            style="msvc",
            standard="c17",
            flags=("/MT", "/D_CRT_SECURE_NO_WARNINGS"),
            include_dirs=[include],
            libraries=[import_library],
        )
        windows.require_pe_machine(executable, "x64")
        if name == "abi":
            bindings.c_test(executable, acceptance.env, candidate)
        else:
            with temporary_workspace(candidate, prefix="c-installed-") as fixture:
                bindings.run(executable, fixture, env=acceptance.env)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--native-only",
        action="store_true",
        help="Export the checked native library for a subsequent combined package",
    )
    args = parser.parse_args(argv)
    artifact_root = load("vm_environment").artifacts_dir()
    artifacts, windows = (load(name) for name in ("artifacts", "windows"))
    acceptance = X64Acceptance(ROOT)
    acceptance.env = dict(configure_sqlite(acceptance.env), DOTNET_BIN=str(acceptance.dotnet))
    before = acceptance_source(ROOT, match_actions=True), support_inputs(ROOT)
    prepare_generated(ROOT, env=acceptance.env)
    native = ffi_product(ROOT)
    built = acceptance.build(native)
    with temporary_workspace(built.parent, prefix="c-consumer-") as candidate:
        library, import_library, native_receipt = acceptance.stage(native, built, candidate)
        run_c_fixtures(candidate, acceptance, native, import_library)
        bindings.managed_tests(acceptance.dotnet, acceptance.env, library, runtime=RID)
        expected = {
            path.name: native_receipt["outputs"][path.name] for path in (library, import_library)
        }
        if artifacts.hashes((library, import_library), candidate) != expected:
            raise ValueError("The verified native library changed during consumer acceptance")
    package = None
    if not args.native_only:
        package = pack_declared(ROOT, (RID,), environment=acceptance.env, native=native)
        bindings.run(
            *load("consumers.nuget").command(package, "--windows-architecture", "x64"),
            env=acceptance.env,
        )
    if (acceptance_source(ROOT, match_actions=True), support_inputs(ROOT)) != before:
        raise ValueError("SDK inputs changed during Windows acceptance")
    with artifacts.build_lock(ROOT / ".native-build"):
        verified = windows.verify_artifact(native, "x64", environment=acceptance.env)
        if verified != (built, native_receipt):
            raise ValueError("The native build changed during Windows acceptance")
        if artifact_root is not None:
            if (
                built.is_symlink()
                or built.is_junction()
                or any(path.is_symlink() or path.is_junction() for path in built.rglob("*"))
            ):
                raise ValueError("Windows native export requires ordinary build outputs")
            receipt_path = built / "native-build.json"
            inventory = native_receipt["outputs"] | {
                receipt_path.name: artifacts.file_sha256(receipt_path)
            }
            export_native(built, inventory, artifact_root)
    if package is not None:
        packages = {package.name: artifacts.file_sha256(package)}
        receipt = {
            "source": before[0][0],
            "target": native_receipt["target"],
            "runtime": RID,
            "hostArchitecture": acceptance.host,
            "executionMode": "x64-emulation" if acceptance.host == "arm64" else "native",
            "dotnetVersion": acceptance.dotnet_version,
            "abiVersions": native_receipt["abiVersions"],
            "nativeSha256": native_receipt["outputs"][library.name],
            "packages": packages,
            "windowsRuntimeTested": True,
        }
        publish_package_evidence(
            package.parent,
            receipt,
            receipt_name=RECEIPT,
            destination=(artifact_root or (ROOT / "build/windows")) / RID,
        )
    print(f"Windows {RID} static-CRT acceptance passed on {acceptance.host}.")


if __name__ == "__main__":
    main()
