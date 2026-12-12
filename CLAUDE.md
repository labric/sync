# General
## Code
Prefer fewer lines when clarity doesn't suffer. Before writing a new function, look for an existing one to reuse or adapt.

### Comments
Code should not need comments. When code needs an explanation, change the code: rename it, extract a function, or add a type. Only these comments stay:

- License headers.
- Behavior forced by something we can't change, such as a library bug, a vendor API, an OS quirk, or a protocol. Link the issue or specification when one exists.
- Docstrings that document a public interface. Exporting code within this repository does not make it a public interface.
- Lint suppressions for a rule that is wrong in that spot. A suppressed rule that catches real bugs means the code needs fixing.

When unsure whether a comment qualifies, delete it. When you change code that a non-qualifying comment describes, delete the comment instead of updating it. A comment that justifies a workaround in our own code marks code to fix, not a comment to shorten. A comment that states a rule, such as "keep in sync with X" or "do not remove", belongs in a test, type, or lint that enforces the rule.

Write the comments that stay for someone opening the file cold, never about the change that produced them. Use the style of Google developer documentation: plain, factual prose in simple declarative sentences. No aphorisms, no flourishes, no narration.

### Style
- **Rust**: Standard Rust conventions. Use `tokio` for async. State is `Arc<Mutex<T>>` managed via Tauri `manage()`.
- **TypeScript**: ESM modules. The path alias `@/` maps to `src/`. Use shadcn/ui components from `@/components/ui/`.
- **CSS**: Tailwind v4 utility classes. No separate CSS modules.

## Project
Labric Sync is a Tauri 2 desktop app that watches a local folder and uploads file changes to the Labric platform. The frontend is React 19 and TypeScript, and the backend is Rust.

- This project uses Tauri v2, not v1. Reference https://v2.tauri.app/llms.txt for Tauri APIs, plugins, and patterns.
- Test coverage is thin, so be careful with refactors. Rust tests live in `src-tauri/tests/`, and `pnpm test` runs a few frontend unit tests.
- Do not tighten the CSP in `tauri.conf.json`, which is `null`, without testing.
- After the platform's API types change, run `pnpm types` and commit the result.

### Commands
```bash
pnpm install              # Install frontend dependencies
pnpm tauri dev            # Run dev (Vite on :1420 + Tauri window)
pnpm tauri build          # Production build
pnpm types                # Generate TS types from OpenAPI spec
pnpm test                 # Run frontend unit tests (Node test runner)
cargo check --manifest-path src-tauri/Cargo.toml   # Check Rust code
cargo clippy --manifest-path src-tauri/Cargo.toml   # Lint Rust code
```

### Architecture
- **Frontend** (`src/`): React 19, TanStack Router (file-based), Tailwind v4, shadcn/ui. Protected routes live under `src/routes/_protected/`.
- **Backend** (`src-tauri/src/`): Rust, Tauri 2, tokio async runtime. Key modules are `lib.rs` (commands and file watcher), `upload.rs` (queue processor), and `heartbeat.rs` (30s heartbeat loop).
- **IPC**: The frontend calls Rust with `invoke()` commands. Rust pushes to the frontend with `emit()` events: `file_changes`, `file_upload_statuses`, `upload_progress`, `upload_failed`, `heartbeat_status`.
- **File activity**: Batched, not sent per file. `file_changes` and `file_upload_statuses` carry lists, sent about every 100ms along with the latest `upload_progress` (`src-tauri/src/activity.rs`).
- **Auth**: JWT tokens are stored in Tauri Store, which persists to `settings.json` in the app data directory, not the project. Pairing uses a 6-digit device code flow.
- **File watcher**: Uses the `notify` crate, which reads native OS events instead of polling. On macOS it uses FSEvents, not the `macos_kqueue` feature, which opens every watched file.
- **Uploads**: The queue runs as a background tokio task started in `setup()`, so it is always running while the app is open. Uploads are batched, at most 1000 per batch, with presigned URLs from `/api/sync/upload-urls`. CRC32C hashes (base64, big-endian) deduplicate files.

### Environment
- The app requires the Labric platform backend: `http://localhost:3000` for dev, `https://platform.labric.co` in prod.
- `VITE_SERVER_URL` sets the API base URL in `.env.local` and `.env.production`.

### CI and releases
- Every PR runs `checks.yml`: the frontend build and tests, the Rust tests on Linux, macOS, and Windows, and clippy with warnings as errors.
- `build.yml` packages a PR and checks pairing in the packaged app only when the PR changes something that shapes the package. See `.github/scripts/package-scope.sh`.
- A push to `main` runs GitHub Actions builds for macOS (x86_64 and aarch64), Linux, and Windows.
- Builds are code-signed with Apple notarization and DigiCert for Windows.
- The Tauri updater plugin pulls auto-updates from GitHub Releases.

## Git, Linear, and pull requests
Never commit to `main`. Check the current branch before committing, especially after a PR merges.

For tracked work, use the branch name Linear generates, such as `eng-1843-send-one-heartbeat-on-sync-start-instead-of-two`, so the PR links to its issue. Untracked hotfixes can use another name.

Every PR must bump the version in all three places: `package.json`, `src-tauri/Cargo.toml`, and `src-tauri/tauri.conf.json`. Use a patch bump unless told otherwise.

### PR titles
Format: `[Tag] Imperative summary of the change`, e.g. `[Improvement] Prompt to pair again when the server rejects the device's token`. Don't include the issue ID. Pick exactly one tag:

- `[Feature]`: new user-facing capability
- `[Improvement]`: enhancement to existing behavior, performance, or developer experience
- `[Bugfix]`: fixes incorrect behavior
- `[Refactor]`: restructures code without changing behavior
- `[Maintenance]`: dependencies, tooling, CI, cleanup

### PR descriptions
Follow `.github/pull_request_template.md`. Write for a reader with no implementation context: say what changes and why in a few plain sentences, and leave the how to the diff. A reviewer should be able to read one in under a minute.
