# Before you continue

Thank you for contributing to AsterDrive.

**Required reading:** Before writing or changing code, follow the organization's [agent-guidelines](https://github.com/AsterCommunity/agent-guidelines) (`engineering-standards.md` first, along with the applicable rules). Pull requests that do not follow those requirements are not eligible to merge.

## Project status

AsterDrive is under active development before 1.0. Behavior, configuration and storage formats may change between releases. Pull requests are reviewed on a best-effort basis with uneven maintainer availability; there is no guaranteed response or merge time.

## What helps a pull request land

- Open an issue first for anything larger than a small fix, and keep the change inside AsterDrive's scope: file infrastructure and self-hosted operations, not a full private-cloud suite.
- Target `master`, use conventional commits, and follow the conventions in [CONTRIBUTING.md](https://github.com/AsterCommunity/AsterDrive/blob/master/CONTRIBUTING.md).
- Add tests for the changed behavior and run the relevant checks: targeted `cargo nextest`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, and `bun run check` / `bun run build` when the frontend changes. State which database backends you ran (SQLite, PostgreSQL, MySQL) and what you did not.
- If the OpenAPI schema changes, regenerate the frontend API types and include the generated diff; do not hand-edit generated files.
- Fill in the pull request template, including migrations, runtime configuration changes and upgrade notes. New storage providers or connectors need the provider evidence section.
- Do not include real user data, secrets or credentials, and report security issues privately as described in [SECURITY.md](https://github.com/AsterCommunity/AsterDrive/blob/master/SECURITY.md), never in a public pull request.

AI-assisted work is allowed under the [AI-assistance policy](https://github.com/AsterCommunity/AsterDrive/blob/master/.github/ai-policy.md), but you remain accountable for understanding and verifying every change. Commits must not carry AI attribution (`Co-Authored-By` naming an AI tool, `Generated with`, or bot emoji); the automation will request changes until they are removed.
