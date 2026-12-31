# Contributing to SooprDE

For a bug report, include the version, backend (`tty` or `winit`), steps to
reproduce, expected result and actual result. For rendering issues, include
GPU, output layout and scale. Check whether the issue reproduces with
[the shipped defaults](defaults/soopr.toml).

Share the smallest relevant log excerpt or configuration. Remove account
names, home paths, network identifiers, private window titles and any
credentials. Never include authentication input.

Keep each change focused. Add a regression test alongside the behavior
it covers and describe how to reproduce the original issue. When changing
a setting, check the schema, shipped defaults, Settings controls and existing
user configurations. Changes to IPC should cover both ends of the exchange.

Follow the [development guide](docs/development.md) for checks. Include
the commands you ran, their results and any hardware-dependent checks
still outstanding. Call out changes to login, system services or privilege
boundaries in the pull request.
