#!/usr/bin/env python3
"""Build Configuration Storage for Windows x64 and run its public C fixtures."""

from pathlib import Path

from sdk_tooling.manifest import read_section
from sdk_tooling.windows_delivery import accept_x64

ROOT = Path(__file__).resolve().parents[1]


def configure_sqlite(environment):
    target_flags = {"cflags_x86_64-pc-windows-msvc", "cflags_x86_64_pc_windows_msvc"}
    env = {key: value for key, value in environment.items() if key.lower() not in target_flags}
    # Build the bundled SQLite C code against the same static CRT as Rust.
    env.update(CFLAGS_x86_64_pc_windows_msvc="/MT", LIBSQLITE3_SYS_USE_PKG_CONFIG="0")
    return env


def main():
    abi_fixture = read_section(ROOT, "checks")["bindings"]["abi_fixture"]

    def store_argument(source, work):
        return (work / "store" if source == ROOT / abi_fixture else work,)

    host = accept_x64(
        ROOT,
        c_fixture=abi_fixture,
        additional_c_fixtures=("fixtures/consumers/c/main.c",),
        c_arguments=store_argument,
        c_flags=("/MT", "/D_CRT_SECURE_NO_WARNINGS"),
        configure_environment=configure_sqlite,
        workspace_checks=False,
    )
    print(f"Windows x64 static-CRT C acceptance passed on {host}.")


if __name__ == "__main__":
    main()
