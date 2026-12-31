# Working in this repository

- Read the relevant [architecture notes](docs/architecture.md) and nearby
  tests before changing behavior. Treat the code and shipped defaults as
  authoritative when older source comments disagree.
- Keep `soopr-core` independent of Smithay, Wayland and desktop services.
  Avoid `unwrap()`, `expect()` and unchecked indexing in runtime paths.
- Keep expensive image processing and blocking system calls off the
  compositor event loop. Bound queues and validate client input.
- Preserve executable bits, the `packaging/soopr-sysmon` symlink, installed
  paths and helper permissions. Update packaging tests with installer changes.
- Use temporary homes and mocked services for integration tests. Use
  `--dry-run` or an empty `DESTDIR` for installer checks. Do not change
  the host login manager or authenticate with real credentials during tests.
- Follow [Development](docs/development.md) for formatting, Clippy, release
  tests and GTK checks. Report what ran and any remaining gaps.
