"""ConfigurationStorage ABI fixture and package acceptance boundaries."""

import hashlib
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from sdk_tooling import artifacts, workspaces

from distribution import verify_bindings as bindings
from distribution import verify_windows as windows


class SDKToolPolicyTests(unittest.TestCase):
    def test_macos_dotnet_uses_the_selected_sdk_runtime_and_requires_the_pinned_version(self):
        dotnet = "/fixture/x64/dotnet"
        env = {"DOTNET_BIN": dotnet}
        with (
            patch.object(bindings, "select_dotnet_host", return_value=(dotnet, None, False)),
            patch.object(bindings, "pinned_sdk_version", return_value="10.0.404"),
            patch.object(bindings, "macos_dotnet_sdk", return_value=("10.0.404", "osx-x64")) as sdk,
        ):
            self.assertEqual(bindings.macos_dotnet(env), (dotnet, "osx-x64"))
            sdk.assert_called_once_with(dotnet, cwd=bindings.ROOT, env=env)
            sdk.return_value = ("10.0.403", "osx-x64")
            with self.assertRaisesRegex(SystemExit, r"10\.0\.404.*global\.json"):
                bindings.macos_dotnet(env)

    def test_c_test_owns_and_removes_only_disposable_child(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            observed = []

            def run(*args, **kwargs):
                self.assertEqual(args[0], "owned-test")
                child = Path(args[1])
                self.assertEqual(child.parent.parent, output)
                self.assertFalse(child.exists())
                child.mkdir()
                (child / "fixture").write_text("owned")
                observed.append(child)

            with patch.object(bindings, "run", side_effect=run):
                bindings.c_test("owned-test", {}, output)
            self.assertFalse(observed[0].parent.exists())

    def test_managed_fixture_uses_declared_project_and_explicit_native_path(self):
        library = Path("/fixture/CConfigurationStorage")
        dotnet = Mock()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            project = root / "NativeTests.csproj"
            project.touch()
            (root / "sdk-tooling.toml").write_text(
                '[checks.windows_bindings]\nprojects = ["NativeTests.csproj"]\n'
                'arguments = ["--native"]\n',
                encoding="utf-8",
            )
            with (
                patch.object(bindings, "ROOT", root),
                patch.object(bindings, "load", return_value=dotnet) as load,
            ):
                bindings.managed_tests("dotnet", {}, library, runtime="win-x64")
        load.assert_called_once_with("dotnet")
        run = dotnet.run_managed
        self.assertEqual(run.call_args.args, ("dotnet", project))
        self.assertEqual(run.call_args.kwargs["cwd"], root)
        self.assertEqual(
            run.call_args.kwargs["nuget_config"], root / "bindings/dotnet/NuGet.Config"
        )
        self.assertEqual(run.call_args.kwargs["arguments"], ("--native",))
        self.assertEqual(run.call_args.kwargs["runtime"], "win-x64")
        self.assertTrue(run.call_args.kwargs["verify_style"])
        self.assertEqual(
            run.call_args.kwargs["properties"],
            {
                "ConfigurationStorageNativeLibrary": str(library),
                "UseSharedCompilation": "false",
            },
        )

    def test_managed_acceptance_rejects_managed_only_mode(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            (root / "NativeTests.csproj").touch()
            (root / "sdk-tooling.toml").write_text(
                '[checks.windows_bindings]\nprojects = ["NativeTests.csproj"]\narguments = []\n',
                encoding="utf-8",
            )
            with (
                patch.object(bindings, "ROOT", root),
                patch.object(bindings, "load") as load,
                self.assertRaisesRegex(ValueError, "requires --native"),
            ):
                bindings.managed_tests("dotnet", {}, Path("/fixture/CConfigurationStorage"))
            load.assert_not_called()

    def test_missing_framework_fails_before_any_native_build(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            (root / "sdk-tooling.toml").write_text(
                '[checks.rust_c.c]\nframework = "retained/Custom.framework"\n', encoding="utf-8"
            )
            with (
                patch.object(bindings, "ROOT", root),
                patch.object(sys, "platform", "darwin"),
                patch.object(sys, "argv", ["verify_bindings.py"]),
                patch.object(bindings, "load") as load,
            ):
                with self.assertRaisesRegex(SystemExit, "Parent-built"):
                    bindings.main()
                load.assert_not_called()

    def test_binding_acceptance_detects_changes_to_the_verified_native_snapshot(self):
        cases = (
            ("verification receipt", "receipt changed during verification"),
            ("fixture receipt", "framework changed during bindings acceptance"),
            ("fixture library", "framework changed during bindings acceptance"),
        )
        for change, error in cases:
            with self.subTest(change=change), tempfile.TemporaryDirectory() as directory:
                root = Path(directory).resolve()
                artifact = root / "Artifacts/CExample.xcframework"
                library = artifact / "macos-arm64_x86_64/CExample.framework/CExample"
                library.parent.mkdir(parents=True)
                library.write_bytes(b"accepted library")
                receipt = artifact.with_name("native-build.json")
                receipt.write_text(
                    json.dumps({"outputs": artifacts.hashes([library], root)}), encoding="utf-8"
                )
                native = Mock(
                    artifact=artifact, module="CExample", receipt=receipt, ffi=root / "ffi"
                )
                changed = receipt if change == "fixture receipt" else library
                check_c = Mock(side_effect=lambda **_: changed.write_bytes(b"changed"))
                tools = {"artifacts": artifacts, "binding_checks": Mock(check_c=check_c)}
                if change == "verification receipt":
                    native.verify.side_effect = lambda _, path=receipt: path.write_bytes(b"changed")
                with (
                    patch.object(bindings, "ROOT", root),
                    patch.object(bindings, "framework_binary", return_value=library),
                    patch.object(bindings, "prepare_generated"),
                    patch.object(bindings, "xcframework", return_value=native),
                    patch.object(bindings, "load", side_effect=tools.__getitem__),
                    patch.object(sys, "platform", "darwin"),
                    patch.object(sys, "argv", ["verify_bindings.py", "--c-only"]),
                    self.assertRaisesRegex(SystemExit, error),
                ):
                    bindings.main()
                native.verify.assert_called_once()
                if change == "verification receipt":
                    check_c.assert_not_called()
                else:
                    check_c.assert_called_once_with(
                        source=native.ffi / "tests/c/abi.c",
                        include_dirs=(native.ffi / "include",),
                        library=library,
                        work_parent=root / "build/bindings",
                        argv=(),
                    )
                self.assertFalse((root / "build/bindings/acceptance.json").exists())

    def test_windows_sqlite_uses_static_crt_without_overwriting_worker_environment(self):
        env = {
            "CARGO_ENCODED_RUSTFLAGS": "-Ctarget-feature=+crt-static",
            "CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER": "/fixture/tools/link.exe",
            "CFLAGS_x86_64-pc-windows-msvc": "/MD",
            "LIBSQLITE3_SYS_USE_PKG_CONFIG": "1",
        }
        before = dict(env)
        result = windows.configure_sqlite(env)
        self.assertEqual(env, before)
        self.assertEqual(result["CFLAGS_x86_64_pc_windows_msvc"], "/MT")
        self.assertEqual(result["LIBSQLITE3_SYS_USE_PKG_CONFIG"], "0")
        self.assertNotIn("CFLAGS_x86_64-pc-windows-msvc", result)
        self.assertEqual(
            result["CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER"],
            env["CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER"],
        )

    def test_windows_rejects_relative_artifact_root_before_selecting_dotnet(self):
        with (
            patch.dict(os.environ, {"VM_RUNNER_ARTIFACTS_DIR": "relative"}, clear=True),
            self.assertRaisesRegex(ValueError, "VM_RUNNER_ARTIFACTS_DIR must be an absolute path"),
        ):
            windows.main([])

    def test_windows_publishes_the_accepted_package_from_the_pack_directory(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            built = root / "native" / "win-x64"
            artifact_root = root / "evidence"
            package = root / "packages" / "ConfigurationStorage.0.1.0.nupkg"
            package.parent.mkdir()
            package.write_bytes(b"accepted package")
            sibling = package.with_name("other.nupkg")
            sibling.write_bytes(b"unrelated package")
            dll, import_library = "configuration_storage.dll", "configuration_storage.dll.lib"
            payloads = {
                dll: b"fixture library",
                import_library: b"fixture import library",
                "ThirdParty/notice.txt": b"fixture notice",
            }
            receipt = {
                "target": "x86_64-pc-windows-msvc",
                "abiVersions": {"configuration_storage_abi_version": 1},
                "outputs": {
                    name: hashlib.sha256(data).hexdigest() for name, data in payloads.items()
                },
            }

            def stage(_native, _built, candidate):
                for name in (dll, import_library):
                    (candidate / name).write_bytes(payloads[name])
                return candidate / dll, candidate / import_library, receipt

            receipt_bytes = json.dumps(receipt, indent=2).encode()
            for name, data in (payloads | {"native-build.json": receipt_bytes}).items():
                path = built / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(data)
            acceptance = Mock(env={}, host="x64", dotnet="dotnet", dotnet_version="10.0.404")
            acceptance.build.return_value = built
            acceptance.stage.side_effect = stage
            tools = {
                "artifacts": artifacts,
                "vm_environment": Mock(artifacts_dir=Mock(return_value=artifact_root)),
                "windows": Mock(verify_artifact=Mock(return_value=(built, receipt))),
                "consumers.nuget": Mock(command=Mock(return_value=("nuget-consumer",))),
            }
            remove = tempfile.TemporaryDirectory._rmtree
            locked = PermissionError("Windows is still releasing the C fixture")
            locked.winerror = 5

            def remove_after_release(name, *args, **kwargs):
                if Path(name).name.startswith("c-consumer-") and not wait.called:
                    raise locked
                return remove(name, *args, **kwargs)

            with (
                patch.object(windows, "ROOT", root),
                patch.object(windows, "acceptance_source", return_value=("a" * 40, None)),
                patch.object(windows, "support_inputs", return_value={}),
                patch.object(windows, "X64Acceptance", return_value=acceptance),
                patch.object(windows, "load", side_effect=tools.__getitem__),
                patch.object(windows, "ffi_product") as windows_native,
                patch.object(windows, "prepare_generated"),
                patch.object(windows, "run_c_fixtures"),
                patch.object(windows, "pack_declared", return_value=package) as pack,
                patch.object(bindings, "managed_tests"),
                patch.object(bindings, "run"),
                patch.object(
                    tempfile.TemporaryDirectory, "_rmtree", side_effect=remove_after_release
                ),
                patch.object(workspaces.time, "sleep") as wait,
                patch.object(
                    windows, "publish_package_evidence", wraps=windows.publish_package_evidence
                ) as publish,
            ):
                windows.main([])

            wait.assert_called_once_with(0.1)
            self.assertFalse(any(built.parent.glob("c-consumer-*")))
            pack.assert_called_once_with(
                root, ("win-x64",), environment=acceptance.env, native=windows_native.return_value
            )
            self.assertEqual(publish.call_args.args[0], package.parent)
            exported = artifact_root / "sdk-windows/win-x64"
            self.assertEqual(
                {
                    path.relative_to(exported).as_posix(): path.read_bytes()
                    for path in artifacts.files(exported)
                },
                payloads | {"native-build.json": receipt_bytes},
            )
            output = artifact_root / "win-x64"
            self.assertEqual(
                {path.name for path in output.iterdir()}, {package.name, windows.RECEIPT}
            )
            self.assertEqual((output / package.name).read_bytes(), b"accepted package")
            evidence = json.loads((output / windows.RECEIPT).read_text(encoding="utf-8"))
            self.assertEqual(evidence["packages"], {package.name: artifacts.file_sha256(package)})
            self.assertEqual(sibling.read_bytes(), b"unrelated package")


if __name__ == "__main__":
    unittest.main()
