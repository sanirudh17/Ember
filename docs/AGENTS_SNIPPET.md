# AGENTS.md / CLAUDE.md Snippet for Ember CLI

Paste the block below into your project's `AGENTS.md` or `CLAUDE.md` (or your global user instructions):

```markdown
## Keep-awake (`ember` CLI)

- Do **not** run `ember hold` for ordinary turns — Ember's agent hooks already keep Windows awake while you work.
- Use `ember` **only** for long-running work that will outlive your turn (background builds, long test suites, deploys, migrations).
- Prefer `ember run --label "<task>" -- <command>` for wrapped commands (auto-releases on exit or crash and preserves exit codes).
- For detached background work, start with `ember hold start --for <dur> --label "<task>" [--pid <N>]` (default `2h`, max `12h`), save the printed hold ID, and **always** call `ember hold end <id>` when finished (or pass `--pid <N>` so Ember releases when the process exits).
- Use `ember hold extend <id> 30m` if a job needs more time, and `ember status --json` to inspect active holds. Never use `--all` unless you own every command hold.
```
