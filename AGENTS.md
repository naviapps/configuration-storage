# Configuration Storage

Follow the public contract in [README.md](README.md) and in the doc comments of
[src/lib.rs](src/lib.rs).

Payload bytes are opaque. Applications own schemas, validation, migration of their contents, editing,
save timing and UI. Never bring their models, legacy keys, commercial policy or platform UI into this
crate.

Installed applications hold stores. Keep reading every earlier file format, owner marker and recovery
copy.

Never seed over a store that is unreadable, foreign, newer or missing its selected file. Keep the
replaced files on restore. Copy a SQLite file with its sidecars before SQLite can recover it. Such raw
copies are evidence, not verified backups. Reading must not let an old edit overwrite newer data.
Verify a backup again on restore, after the application has checked its payload.

A test that needs a race changes the files from the phase hook in [src/tests.rs](src/tests.rs), never
by timing. Use temporary stores only.

Use `mise run check`. It lints the code of every platform but tests only the current one. Report
which platforms you ran.

Use Git revisions during development. Create version tags and releases only when asked. For a
release, update the version in `Cargo.toml` and `Cargo.lock`, commit to `main` and push a matching
tag such as `v0.2.0`. The Release workflow publishes it.

Write maintained code, comments and documentation in English.
