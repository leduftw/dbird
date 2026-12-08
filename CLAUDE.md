# dbird

A fully playable terminal recreation of Flappy Bird in Rust (ratatui, crossterm,
rodio), plus an opt-in global leaderboard: a Cloudflare Worker with D1 in
`leaderboard/`.

## Commands

```sh
cargo run --release                     # play
cargo run --release -- --online Name    # play against the global leaderboard
cargo fmt --check && cargo clippy --all-targets --all-features -- -D warnings && cargo test
```

The leaderboard has its own checks, run from `leaderboard/`:

```sh
npm ci && npm test
npx wrangler d1 migrations apply DB --local
npx wrangler deploy --dry-run
```

Deploying the leaderboard is still manual (`npm run deploy` after `npx wrangler login`).

## Layout

- `src/game.rs` holds the physics and seeded pipe generation, independent of the
  terminal, so gameplay is tested without driving one. `src/ui.rs` and
  `src/terminal.rs` draw it; `src/audio.rs` plays the sounds.
- `src/online.rs` talks to the leaderboard. Its address is built in, and the
  `DBIRD_LEADERBOARD_URL` variable overrides it at run time or at build time.
- `src/telemetry.rs` is the opt-in gameplay telemetry of online games: the
  question asked once, `dbird telemetry`, and the record of each run, which
  `src/online.rs` queues and sends. Nothing in it runs offline.
- `src/storage.rs` keeps scores and online state outside the repository.
- `src/cli.rs` parses the command line with clap and draws its help in the
  playbook's colors; `src/update.rs` is `dbird update`.
- `assets/sounds/generate.py` synthesizes every sound effect; there are no
  third-party samples.

<!-- playbook:begin -->
## How work lands here

> Managed by [leduftw/playbook](https://github.com/leduftw/playbook) v1. Change it there, not here; `playbook sync` brings this section back in line.

The facts about this repo live in `.github/playbook.toml`. Everything in this section is the same in every repo that follows the playbook.

### Every change

1. **Start from an issue.** Reuse the issue that describes the change, or create one assigned to `leduftw` with at least one label. Its title starts with a capital letter, or `playbook start` refuses it.
2. **Work in your own worktree.** Run `playbook start <issue>`: it creates `~/Developer/.worktrees/dbird/<issue>-<slug>` on branch `dev/leduftw/<issue>-<slug>`, based on the latest `main`. Work only there. Another session may be working at the same time, so never edit the primary checkout; it stays on `main` and only moves with `git pull`.
3. **Commit and push** each finished slice to that branch, without pausing for confirmation.
4. **Open the PR** with `gh pr create --base main`. Its title follows the PR title style below. Put `Closes #<issue>` in the body when the PR fully resolves the issue.
5. **Land it with `playbook finish`.** It waits for the required checks, merges `main` into the branch if `main` has moved on, squash-merges, removes the worktree and the branch, pulls `main`, and confirms the issue is closed. If a check fails, fix it on the branch and run `playbook finish` again.

Sessions that don't change this repo's files (reading, planning, answering questions, running its tools) need no issue and no worktree.

**Never** commit or push to `main` (hooks and a GitHub ruleset refuse it), rebase a branch that's already pushed, or force-push. To catch up with `main`, merge it into your branch.

**Commit style:** start with a lowercase verb that says what the change does, then plain words, with no `feat:`-style prefix and no full stop. Names keep their capitals: `fix Windows installer replacement`, `add opt-in global leaderboard`.

**PR title style:** the same words with a capital first letter: `Fix Windows installer replacement`. The `playbook / title` check rejects titles that break this. A PR title doesn't become the commit: `playbook finish` gives the squash commit on `main` the commit style, so don't use GitHub's merge button.

**Without the `playbook` command** (a cloud session, a fresh machine), do the same by hand:

- start: `git fetch origin`, then `git worktree add -b dev/leduftw/<issue>-<slug> ~/Developer/.worktrees/dbird/<issue>-<slug> origin/main` (a cloud session is already isolated, so a branch from `origin/main` is enough)
- finish: `gh pr checks --watch --required`, then `gh pr merge --squash --subject "<the PR title with a lowercase first letter> (#<PR number>)"`; once the PR shows `MERGED`, `git worktree remove <path>`, `git branch -D <branch>` (`-d` refuses, because squash commits aren't ancestors of `main`) and `git pull --ff-only` in the primary checkout

### Command-line tools

A command-line tool here follows the [Command Line Interface Guidelines](https://clig.dev) and the playbook's [rules for command-line tools](https://github.com/leduftw/playbook#how-command-line-tools-behave), in short:

- `-h`/`--help` print the help, which describes the tool with the repo's GitHub description written as a sentence (a capital first letter and a full stop), and `-V`/`--version` print exactly `<name> <version>`, both to stdout with exit 0. Every tool also takes `help [<command>]` and `version`, even one whose arguments are data: `./help` reaches a file with that name.
- A wrong command, option or value prints a message to stderr and exits 2. A command that ran and failed exits 1.
- Started with no arguments at all, the tool does its default job. If something that job needs isn't set up yet (a token, a terminal), it prints the help plus one line saying what's missing, and exits 0. An explicit command still fails when its requirements are missing; an existing config that can't be read is an error either way.
- Help uses the colors of Python 3.14's `argparse`, only in a terminal, and none with `NO_COLOR`, `TERM=dumb` or `--no-color`.
- Arguments are parsed by the language's standard parser (`argparse`, `clap`, `System.CommandLine`), never by hand.
- `update` (alias `upgrade`) moves to the latest release through whatever installed the tool: `brew upgrade`, `winget upgrade`, `cargo install`, `dotnet tool update`, `uv tool upgrade`, `pipx upgrade`, `pip install --upgrade`, or the release's own installer.
- Every release PR checks these rules against the real binaries on all six platforms, so a release that breaks them doesn't ship.

### Releasing

This repo is published: other people install it.

- `playbook release patch|minor|major` opens a PR that only bumps the version; nobody types a version number. The first release is always 1.0.0, and every later one is exactly the next patch, minor or major.
- That PR builds and smoke-tests every release file on all six platforms. Landing it with `playbook finish` tags the release, publishes it on GitHub Releases and updates the Homebrew tap, WinGet, the one-line installers and crates.io.
- A published release is locked. A broken one is never fixed in place; ship the next patch.
- If a channel fails (an expired token, a WinGet outage), fix the cause, then run `gh workflow run playbook.yml --ref main`. A manual run whose version matches the latest release updates only its channels, from the files already published.
<!-- playbook:end -->
