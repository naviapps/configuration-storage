import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from distribution import verify_windows as windows


class WindowsDistributionTests(unittest.TestCase):
    def test_both_windows_c_fixtures_receive_their_owned_directory_argument(self):
        with (
            tempfile.TemporaryDirectory() as directory,
            patch.object(windows.c_compiler, "compile_c"),
            patch.object(windows.windows, "require_pe_machine"),
            patch.object(windows.subprocess, "run") as run,
        ):
            candidate = Path(directory).resolve()
            native = SimpleNamespace(ffi=candidate)
            windows.run_c_fixtures(candidate, native, candidate / "sdk.dll.lib", candidate, {})

        abi, consumer = run.call_args_list
        abi_work = abi.kwargs["cwd"]
        consumer_work = consumer.kwargs["cwd"]
        self.assertEqual(abi.args[0], (candidate / "abi.exe", abi_work / "store"))
        self.assertEqual(consumer.args[0], (candidate / "c-consumer.exe", consumer_work))
        self.assertEqual(abi_work.parent, candidate)
        self.assertEqual(consumer_work.parent, candidate)
        self.assertNotEqual(abi_work, consumer_work)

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
