# rust-harnes — unified dev commands
# Cargo runs only inside the fleet container rust:1.88.0-bookworm.

set shell := ["bash", "-uc"]
export MSYS_NO_PATHCONV := "1"

default:
    @just --list

# fmt --check + clippy -D warnings + test in the pinned fleet container
gate:
    docker run --rm -v "$(pwd):/src" -w /src -v rust-harnes-cargo:/usr/local/cargo -v rust-harnes-target:/src/target rust:1.88.0-bookworm bash -c "rustup component add --toolchain 1.88.0 rustfmt clippy && cargo fmt --all -- --check && cargo clippy --workspace --all-targets --locked -- -D warnings && cargo test --workspace --locked"
