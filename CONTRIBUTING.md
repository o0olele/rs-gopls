# Contributing to rs-gopls

Report bugs and discuss feature requests in the [issue tracker](https://github.com/o0olele/rs-gopls/issues). For a bug, include the rs-gopls version or revision, OS and architecture, Go version, editor client, and a minimal synthetic Go workspace that reproduces the issue. Report vulnerabilities through the [security policy](SECURITY.md).

For new features, agree on the scope and acceptance criteria before implementation. The project’s planning template also records how to verify behavior and compare navigation performance. [Planning guide](docs/PLANS.md)

## Verify your change

Run these checks from the repository root with the Rust and Go toolchains and a C compiler available.

```sh
cargo fmt --all -- --check
cargo check -p rs-gopls --locked
cargo test -p rs-gopls --locked
```

Python 3 is used by the workspace regression and benchmark tools. Use the relevant regression command from the [README](README.md) for editor and language-server behavior. Write local benchmark results under `bench-results/` and include the workload, environment, and result in the pull request. Use synthetic fixtures and redact local paths and private data before sharing logs or measurements.

Contributions are available under either the [MIT License](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE).
