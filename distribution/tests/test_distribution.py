import unittest
from pathlib import Path
from unittest.mock import patch

from distribution import verify_windows as windows


class WindowsDistributionTests(unittest.TestCase):
    def test_both_windows_c_fixtures_receive_their_owned_directory_argument(self):
        with patch.object(windows, "accept_x64", return_value="x64") as accept:
            windows.main()

        accept.assert_called_once()
        (root,) = accept.call_args.args
        options = accept.call_args.kwargs
        self.assertEqual(options["c_fixture"], "crates/ffi/tests/c/abi.c")
        self.assertEqual(options["additional_c_fixtures"], ("fixtures/consumers/c/main.c",))
        self.assertEqual(options["c_flags"], ("/MT", "/D_CRT_SECURE_NO_WARNINGS"))
        self.assertIs(options["configure_environment"], windows.configure_sqlite)
        self.assertFalse(options["workspace_checks"])

        abi_work, consumer_work = Path("abi-work"), Path("consumer-work")
        arguments = options["c_arguments"]
        self.assertEqual(arguments(root / options["c_fixture"], abi_work), (abi_work / "store",))
        self.assertEqual(
            arguments(root / options["additional_c_fixtures"][0], consumer_work), (consumer_work,)
        )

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
