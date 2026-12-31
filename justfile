default:
  @just --list

fmt:
  cargo fmt --all -- --check

clippy:
  cargo clippy --all-targets --locked -- -D warnings

test:
  cargo test --locked

config-sync:
  python3 scripts/check-config-options.py

migrations:
  ./scripts/check-migrations.sh

nix-check:
  nix flake check

check: fmt clippy test config-sync migrations
