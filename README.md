[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![CI](https://github.com/freemkv/freemkv-engine/actions/workflows/ci.yml/badge.svg)](https://github.com/freemkv/freemkv-engine/actions/workflows/ci.yml)
[![codecov](https://codecov.io/gh/freemkv/freemkv-engine/branch/qa/graph/badge.svg)](https://codecov.io/gh/freemkv/freemkv-engine)

# freemkv-engine

The freemkv rip engine: everything that happens with a disc, shared by every
front-end (CLI, autorip, desktop UI).

It scans discs and images, resolves keys, reads and decrypts, converts titles,
chooses them, and recovers damaged discs with sweep and patch passes. A front-end
describes a rip as a `Plan` and starts it with `run` or `run_with`; log lines,
progress and Cancel go through its `Sink`.

The formats and the drive are crates of their own, in
[libfreemkv](https://github.com/freemkv/libfreemkv): `drive`, `css`, `aacs`, `udf`,
`menus`, `titles`, `packetizer`, `mpeg`, `mkv` and `mp4`.

It is not published on crates.io. Depend on it by git tag, like the other
freemkv crates. Requires Rust 1.88 or later (`rust-version` in `Cargo.toml`).

See [USING_THE_ENGINE.md](USING_THE_ENGINE.md) for integration details and the
required `[patch.crates-io]` block, [CHANGELOG.md](CHANGELOG.md) for release
notes, and [CONTRIBUTING.md](CONTRIBUTING.md) before sending changes.

## License

MIT. See [LICENSE](LICENSE).
