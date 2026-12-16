# Development

```sh
cargo test                          # unit + folder engine + CLI end-to-end (moto test skipped)
cargo clippy --all-targets -- -D warnings

# S3 integration test (gated; skipped by plain `cargo test`):
docker run --rm -p 5050:5000 motoserver/moto
RIPCORD_MOTO_TEST=1 cargo test --test s3_integration
```

Test coverage at v0.1.0 (LLVM region coverage, union across test binaries; the S3 network paths are covered by the gated moto integration test in CI, and the macOS Photos/iCloud integrations by manual live smokes):

| Area | Regions |
| --- | --- |
| `main.rs` (CLI dispatch, via CLI tests) | ~75% |
| `manifest.rs`, `run.rs` | ~70–75% |
| `encrypt.rs`, `macos.rs` | ~66–71% |
| `progress.rs`, `config.rs` | ~60–62% |
| `dest.rs`, `source.rs` | ~44–50% |
| `s3.rs` (signing/retry/planning; live flows via gated moto test) | ~26% |
| `photos.rs` (PhotoKit/Swift exporter; manual smoke only) | 0% automated |

See [CONTRIBUTING.md](../CONTRIBUTING.md) for the contribution workflow and release process.
