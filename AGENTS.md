# Agent Guidelines

## Git workflow
- Work directly on `main`; push every change to `main`.
- One commit per fix or feature — never bundle unrelated changes.
- Write clear commit messages describing the fix or feature.

## Documentation
- Update docs with every fix or feature: `README.md`, `CHANGELOG.md`, and `docs/` as relevant.
- Docs changes go in the same commit as the code they describe.

## Changelog and versioning
- Keep a changelog in `CHANGELOG.md` following [Keep a Changelog](https://keepachangelog.com/en/1.1.0/):
  record every user-visible change under `## [Unreleased]` in the matching section
  (`Added`, `Changed`, `Deprecated`, `Removed`, `Fixed`, `Security`).
- Version with [Semantic Versioning 2.0.0](https://semver.org/spec/v2.0.0.html) (`MAJOR.MINOR.PATCH`):
  MAJOR for breaking changes, MINOR for backward-compatible features, PATCH for backward-compatible fixes.
- On release, move `[Unreleased]` entries to `## [X.Y.Z] - YYYY-MM-DD`, bump `version` in `Cargo.toml`
  to match, and tag the release commit `vX.Y.Z` (annotated tag, pushed with the commit).
- Name versioned files consistently with the same version: `anything-vX.Y.Z-<platform>.<ext>`
  (for example `anything-v0.1.0-windows-x64-setup.exe`).
