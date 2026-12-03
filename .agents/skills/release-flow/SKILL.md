---
name: release-flow
description: >-
  Run or guide the release workflow for gpui-notes using Conventional Commits,
  Release Please, and GitHub Actions Windows release builds. Use whenever the
  user asks to make a release, cut a version, batch features into a release,
  prepare a release-ready PR, merge a Release Please PR, verify published
  Windows release assets (Notes-Setup.exe, notes.exe, SHA256SUMS.txt), or
  rebuild release assets for an existing tag.
---

# Release Flow (`gpui-notes`)

This repository uses trunk-based development on `main` with Conventional Commits (`pr-guard.yml@v1`), Release Please (`release-please.yml@v1`), and a Windows release build job (`.github/workflows/release.yml`).

## Core Rules

- **Never manually bump** `Cargo.toml`, `Cargo.lock`, `.release-please-manifest.json`, `CHANGELOG.md`, or push `v*` tags for normal releases—Release Please owns versioning and tagging.
- **Always use Conventional Commit PR titles** with a lowercase subject (enforced by `pr-guard`, e.g. `feat: add quick export`, `fix: preserve window position`).
- **Always Squash and merge** feature/fix PRs into `main` using the PR title so `CHANGELOG.md` has one clean entry per PR.
- **Batching multiple changes:** Leave the open `chore(main): release X.Y.Z` PR unmerged while merging additional PRs into `main`. Release Please updates that same PR automatically without releasing anything until you merge it.

### Version Bump Rules

| PR title prefix | Bump | Updates Release PR? |
| --- | --- | --- |
| `fix:` / `perf:` | Patch (`0.4.0` -> `0.4.1`) | Yes |
| `feat:` | Minor (`0.4.0` -> `0.5.0`) | Yes |
| `feat!:` or `BREAKING CHANGE:` footer | Minor on `0.x`, Major on `1.x+` | Yes |
| `docs:`, `chore:`, `refactor:`, `test:`, `ci:` | None | No |

To force a specific version (e.g., `1.0.0`), include a commit footer `Release-As: 1.0.0` in a PR merged to `main`.

## Workflow

First determine which step the user needs by inspecting git/GitHub state:

```powershell
git status -s
gh pr list --state open --json number,title,headRefName,labels
```

### 1. Ship Feature or Fix PR into the Next Release

1. Verify local checks pass before pushing:
   ```powershell
   cargo clippy --all-targets -- -D warnings
   cargo test --all-targets
   cargo check --locked --all-targets
   ```
2. Push the branch and open a PR against `main` with a valid lowercase Conventional Commit title.
3. Verify CI checks (`pr-guard / Conventional PR Title` and `rust / Rust (windows-latest)`) pass:
   ```powershell
   gh pr checks <pr-number>
   ```
4. Confirm with the user, then **Squash and merge** (`gh pr merge <pr-number> --squash`).
5. Ask whether to keep batching more PRs or cut the release now.

### 2. Cut and Publish a Release (Merge the Release PR)

1. Locate the open Release Please PR (`chore(main): release X.Y.Z`, labeled `autorelease: pending`).
   - If none exists yet, check whether `feat:`/`fix:` commits have landed since the last release or whether the `Release` workflow is still running (`gh run list --workflow release.yml --limit 3`).
2. Inspect the Release PR checks and diff:
   ```powershell
   gh pr view <pr-number> --json title,mergeable,statusCheckRollup,files
   gh pr diff <pr-number>
   ```
3. Verify all of the following before merging:
   - `pr-guard / Conventional PR Title` and `rust / Rust (windows-latest)` both passed.
   - `Cargo.toml`, `Cargo.lock` (`notes` package), and `.release-please-manifest.json` all bump to the same version.
   - `CHANGELOG.md` reflects the expected changes and no intended feature PR is still unmerged.
4. Report the target version, changelog summary, and check status to the user and **confirm before merging**.
5. Merge the Release PR (`gh pr merge <pr-number> --squash`).
6. Watch the `Release` workflow until both `release-please` and `Build & Upload Windows Release` complete:
   ```powershell
   gh run list --workflow release.yml --limit 3
   gh run watch <run-id>
   ```

### 3. Verify Published Release Assets (Required for In-App Updates)

Check the published GitHub Release:

```powershell
gh release view vX.Y.Z --json tagName,isDraft,isPrerelease,assets
```

Confirm:
- `isDraft` is `false` and `isPrerelease` is `false`.
- All three assets are present (the in-app updater in `src/updater.rs` ignores releases missing the target binary or checksums):
  - `Notes-Setup.exe`
  - `notes.exe`
  - `SHA256SUMS.txt`

## Recovery: Rebuild Assets for an Existing Tag

If `release-please` created the tag/release but the Windows build failed, re-trigger only the Windows build and upload job:

```powershell
gh workflow run release.yml -f tag=vX.Y.Z
```

Then re-run step 3 to confirm all three assets are uploaded.
