# Working in this repository

- Check the [architecture](docs/architecture.md), nearby tests and
  [shipped defaults](defaults/soopr.toml) before changing behavior.
- Use **SooprDE** for the project and **Soopr** in the desktop interface.
  Keep `soopr` in command names, desktop IDs and configuration paths.
- Keep `soopr-core` independent of Smithay, Wayland and desktop services.
  Avoid `unwrap()`, `expect()` and unchecked indexing in runtime paths.
- Keep expensive image processing and blocking system calls off the
  compositor event loop. Bound queues and validate client input.
- Preserve executable bits, the `packaging/soopr-sysmon` symlink, installed
  paths and helper permissions. Update packaging tests with installer changes.
- Use temporary homes and mocked services for integration tests. Use
  `--dry-run` or an empty `DESTDIR` for installer checks. Do not change
  the host login manager or authenticate with real credentials during tests.
- Choose checks from [Development](docs/development.md) that cover the
  change. For documentation, check links, images and command examples.
  Keep planned behavior in the [roadmap](docs/roadmap.md) and record
  implemented changes in the [release notes](CHANGELOG.md).
- Check [asset permissions](ASSETS.md) before adding images. Keep
  credentials, personal paths and private logs out of examples and captures.
