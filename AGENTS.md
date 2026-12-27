# Rust desktop guidelines

Read the [build guide](docs/build.md) and [release checklist](docs/release.md)
before integration. The technical lead owns design, integration and commits. Work only in
the assigned Rust worktree; check the Git root and branch before edits. In
particular, nested worktrees can inherit a parent checkout as the tool cwd.

## Work and ownership

- Use the assigned Git revision for comparisons. Don't build or maintain a
  second C++ implementation.
- No replacement command-line frontend. Preserve desktop launch modes.
- Use stable Rust, edition 2024, Cargo and native Slint Rust bindings. No new
  C++ SDK, custom FFI bridge, unrelated rewrites or unapproved framework.
- Keep network protocol in talk-api, application state and synchronization in
  talk-core, and UI plus operating-system integration in talk-desktop. Keep
  platform-specific dependencies target-scoped. Don't block the UI thread.
- The lead is the only implementation owner. Review and simplification agents
  read frozen sources only. Never revert others' work. Record progress,
  test outcomes and gaps in the assigned work log. Do not edit the
  shared index, commit, stage, install, push or merge unless explicitly assigned.
- For handoffs, use an immutable tree and private scratch files under
  `target/`. Before copying back, compare **all** destination files with
  their starting versions, including expected absences. If any differ,
  stop and report the conflict. Never overwrite another writer's changes.
- Lead commits are focused, with subjects like `feat(chat): restore warm timelines`.
  Unfinished integration is not a release. Record verification limits.

## Validation and safety

- If a guard or sandbox denies access or fails, stop and report the blocker.
  Never create, replace or bypass a hook, change access policies or alter
  files outside this worktree to make a command run.
- Reviewers read immutable Git trees. They never run Cargo, builds, tests or cleanup.
  The lead runs focused tests
  serially with one Cargo home and one target directory; do not duplicate
  dependency builds. See [verification](docs/build.md#isolated-verification).
- Format only owned files during concurrent work. Integration checks include
  cargo fmt, locked builds, Clippy, tests, private UI smoke and package checks.
  Commit Cargo.lock. Keep build products, local dependency caches and test
  scratch files out of Git.
- Fetch dependencies separately. On Linux run tests inside the existing
  scripts/offscreen-test.sh isolation, passing only absolute build tool/cache
  paths as needed. Use offline Cargo for tests. Never run a live desktop
  directly. Use private nonactivating D-Bus and a virtual compositor for UI.
- Synthetic data, isolated temporary config paths and numeric loopback only.
  No real accounts, host session/system buses, profile, credentials, keyring,
  clipboard, notifications, tray, portal, URL handlers, login settings, audio,
  external application servers, calls or uploads. Do not include captured
  secrets or host data in tests, logs, screenshots or documentation.
- Fail closed on origin, account, permission, membership and identity changes.
  Do not disable safeguards to pass a test, silently skip a failing scenario,
  or conflate a passing parser test with a working desktop interaction.
