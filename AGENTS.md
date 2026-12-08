# mail-organizer

Files IMAP mail into folders by rules and a routing tree. One Rust binary
(`src/`), its SQLite migrations (`schema/`), and the NixOS module that runs
it (`nix/module.nix`, with the dashboard and alerts in `nix/monitoring/`).

- Check: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  and `cargo test`. There is no CI. `nix flake check` builds the package,
  which runs the tests, and on Linux evaluates the module.
- The service reads a TOML file that `nix/module.nix` renders from its
  options, and `src/config.rs` rejects a key it does not know: a setting
  needs the option and the field in the same commit.
- A migration is a new `schema/NNNN_name.sql` and its line in `src/db.rs`.
- It runs on artemis as `mail-organizer.service`: web UI on port 8490,
  metrics on 9490, state in `/var/lib/mail-organizer`. cornn-flaek sets it
  up in `modules/services/mail-organizer/default.nix` and pins this
  repository as `mail-organizer`: a change is live once that pin moves and
  artemis is deployed.
