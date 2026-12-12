#!/usr/bin/env python3
"""Test C/.NET and pack a private local package against an unchanged parent-built framework."""

import argparse
import json
import shutil
import subprocess
import sys
from pathlib import Path

from sdk_tooling.adapters import load
from sdk_tooling.c_headers import prepare_generated
from sdk_tooling.check_options import macos_dotnet_sdk, select_dotnet_host
from sdk_tooling.distribution import ordinary_file
from sdk_tooling.dotnet import pinned_sdk_version, subprocess_environment
from sdk_tooling.manifest import read_section
from sdk_tooling.native_plan import sdk_relative_path
from sdk_tooling.nuget import pack_declared
from sdk_tooling.workspaces import temporary_workspace
from sdk_tooling.xcframework import xcframework

ROOT = Path(__file__).resolve().parents[1]
MACOS_RUNTIMES = ("osx-arm64", "osx-x64")


def run(*args, env, cwd=None):
    subprocess.run([str(a) for a in args], cwd=cwd or ROOT, env=env, check=True)


def macos_dotnet(env):
    try:
        dotnet, _, _ = select_dotnet_host(env, None)
        sdk_version, runtime = macos_dotnet_sdk(dotnet, cwd=ROOT, env=env)
    except ValueError as error:
        raise SystemExit(str(error)) from None
    version = pinned_sdk_version(ROOT)
    if sdk_version != version:
        raise SystemExit(f"Use .NET SDK {version}, as pinned in global.json")
    return dotnet, runtime


def framework_binary():
    framework = read_section(ROOT, "checks")["rust_c"]["c"]["framework"]
    path = ROOT / sdk_relative_path(ROOT, framework, "C framework")
    if path.suffix != ".framework":
        raise ValueError("Select a ConfigurationStorage framework bundle")
    return path / path.stem


def managed_tests(dotnet, env, library=None, *, runtime=None):
    selection = read_section(ROOT, "checks")["windows_bindings"]
    projects = selection["projects"]
    if not isinstance(projects, list) or len(projects) != 1:
        raise ValueError("Select one ConfigurationStorage managed acceptance project")
    arguments = selection.get("arguments")
    if arguments != ["--native"]:
        raise ValueError("ConfigurationStorage managed acceptance requires --native")
    native = library is not None
    properties = {"UseSharedCompilation": "false"}
    if native:
        properties["ConfigurationStorageNativeLibrary"] = str(library)
    load("dotnet").run_managed(
        dotnet,
        ordinary_file(ROOT, projects[0]),
        env=env,
        cwd=ROOT,
        nuget_config=ROOT / "bindings/dotnet/NuGet.Config" if native else None,
        arguments=tuple(arguments) if native else (),
        runtime=runtime,
        properties=properties,
        verify_style=native,
    )


def c_test(executable, env, output):
    with temporary_workspace(output, prefix="c-owned-") as directory:
        run(executable, directory / "store", env=env)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--c-only", action="store_true")
    mode.add_argument("--no-package", action="store_true")
    mode.add_argument("--managed-only", action="store_true", help="Run the managed source tests")
    args = parser.parse_args()
    env = dict(subprocess_environment(), DOTNET_CLI_UI_LANGUAGE="en")
    if args.managed_only:
        dotnet = env.get("DOTNET_BIN") or shutil.which("dotnet", path=env.get("PATH"))
        if not dotnet:
            raise SystemExit("Set DOTNET_BIN to the provisioned task-scoped .NET 10 executable")
        managed_tests(dotnet, env)
        return
    if sys.platform != "darwin":
        raise SystemExit("Use the Windows distribution fixture on an owned x64 or ARM64 worker")
    library = framework_binary()
    if not library.is_file():
        raise SystemExit(
            "Parent-built Artifacts/CConfigurationStorage.xcframework is missing; this helper never builds native libraries"
        )
    prepare_generated(ROOT, env=env, verify=True)
    native = xcframework(ROOT)
    artifacts, artifact = load("artifacts"), native.artifact
    if library != artifact / "macos-arm64_x86_64" / (native.module + ".framework") / native.module:
        raise ValueError("Declared C framework differs from the verified native artifact")
    native_receipt = native.receipt.read_bytes()
    native.verify(env)
    if native.receipt.read_bytes() != native_receipt:
        raise SystemExit("Parent-built framework receipt changed during verification")
    before = json.loads(native_receipt)["outputs"]
    binary = library.resolve(strict=True).relative_to(ROOT).as_posix()
    output = ROOT / "build/bindings"
    output.mkdir(parents=True, exist_ok=True)
    receipt = {
        "nativeSha256": before[binary],
        "notRun": ["Windows runtime", "host application integration"],
        "coverage": ["C owned-tempstore ABI"],
    }
    try:
        load("binding_checks").check_c(
            source=native.ffi / "tests/c/abi.c",
            include_dirs=(native.ffi / "include",),
            library=library,
            work_parent=output,
            argv=(),
        )
        if not args.c_only:
            dotnet, rid = macos_dotnet(env)
            env["DOTNET_BIN"] = dotnet
            managed_tests(dotnet, env, library)
            receipt["runtime"] = rid
            receipt["coverage"] += [
                "managed ownership/cancellation/disposal",
                "native disposable stores",
            ]
            if not args.no_package:
                package = pack_declared(ROOT, MACOS_RUNTIMES, environment=env, native=native)
                run(*load("consumers.nuget").command(package, root=ROOT), env=env)
                receipt["packages"] = {package.name: artifacts.file_sha256(package)}
                receipt["coverage"].append("clean local package consumer")
    finally:
        if (
            native.receipt.read_bytes() != native_receipt
            or artifacts.hashes(artifacts.files(artifact), ROOT) != before
        ):
            raise SystemExit("Parent-built framework changed during bindings acceptance")
    (output / "acceptance.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print("Bindings acceptance passed against the unchanged parent-built framework.")


if __name__ == "__main__":
    main()
