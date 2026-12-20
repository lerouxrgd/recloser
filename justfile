# List recipes
default:
    @just --list

# Check formatting of Rust code and Cargo.toml
fmt:
    cargo fmt --check --all
    tombi format --check Cargo.toml
    tombi lint Cargo.toml

# Lint and doc checks for one feature set (e.g. `just lint --features tracing`)
lint *args:
    cargo clippy --all-targets {{ args }} -- -D warnings
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps {{ args }}

# All checks, for every feature set
check: fmt
    just lint
    just lint --features tracing

# Run tests (e.g. `just test --features tracing`)
test *args:
    cargo test {{ args }}

# Minimum supported Rust version, read from Cargo.toml
msrv := `sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml`

# Check that the library builds with the minimum supported Rust version
msrv:
    rustup toolchain install {{ msrv }} --profile minimal
    rustup run {{ msrv }} cargo check --lib
    rustup run {{ msrv }} cargo check --lib --features tracing

# Run benchmarks (e.g. `just bench recloser_simple`)
bench *args:
    cargo bench {{ args }}
