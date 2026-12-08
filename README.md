# dbird

[![CI](https://github.com/leduftw/dbird/actions/workflows/playbook.yml/badge.svg)](https://github.com/leduftw/dbird/actions/workflows/playbook.yml)
[![Latest release](https://img.shields.io/github/v/release/leduftw/dbird)](https://github.com/leduftw/dbird/releases/latest)

A fully playable terminal recreation of the classic Flappy Bird game.

## Install

### Requirements

- [Rust](https://www.rust-lang.org/tools/install) 1.88 or newer — only for building from source
- An interactive terminal

The minimum terminal size is 36 columns by 20 rows. A window at least 36 rows tall is recommended for the fuller portrait view.

### Download a prebuilt binary

Every release ships executables for macOS, Linux and Windows, each for both Arm and Intel/AMD chips, with stable names such as `dbird-macos-arm64.zip` or `dbird-linux-x64.tar.gz`. Grab the archive for your platform from the [latest release](https://github.com/leduftw/dbird/releases/latest), extract it, and run `dbird` from a terminal — no Rust toolchain required. On Linux, audio uses ALSA (`libasound2`), which desktop distributions ship by default. If macOS Gatekeeper blocks a browser-downloaded binary, clear the quarantine flag with `xattr -d com.apple.quarantine dbird`.

Each release also lists every file's checksum in `SHA256SUMS` and carries a signed record of how it was built, which `gh attestation verify <file> --repo leduftw/dbird` checks.

### Run from source

```sh
git clone https://github.com/leduftw/dbird.git
cd dbird
cargo run --release
```

### Package managers and installers

Install with a package manager:

```sh
cargo install dbird                 # crates.io, any platform with Rust
brew install leduftw/tap/dbird      # Homebrew on macOS or Linux
winget install leduftw.dbird        # Windows
```

Each release is submitted to Microsoft's moderated WinGet repository, so a new version can take a while to appear there.

Or use the one-line installer, which picks the build for your machine, checks it against the release's `SHA256SUMS` and installs it without `sudo`:

```sh
curl -fsSL https://github.com/leduftw/dbird/releases/latest/download/dbird-installer.sh | sh
```

```powershell
irm https://github.com/leduftw/dbird/releases/latest/download/dbird-installer.ps1 | iex
```

Set `DBIRD_VERSION` to install a specific version or `DBIRD_INSTALL_DIR` to choose the destination. If the destination isn't on `PATH`, the installer prints the line to add.

Or install the latest development version directly from GitHub:

```sh
cargo install --locked --git https://github.com/leduftw/dbird.git
dbird
```

### Update

```sh
dbird update                        # or: dbird upgrade
```

`dbird update` checks for a newer release and installs it the same way dbird was installed: `brew upgrade leduftw/tap/dbird` for Homebrew, `winget upgrade --id leduftw.dbird` for WinGet, `cargo install dbird --locked` for Cargo, and the one-line installer again, into the same folder, for everything else. A new version reaches WinGet only after Microsoft's review, so until it does, `dbird update` says the release isn't on WinGet yet. A binary built with `cargo build` isn't updated this way; pull and rebuild it instead.

## Usage

### Controls

| Key | Action |
| --- | --- |
| `Enter` | Start / retry |
| `Space`, `↑`, `W`, `K`, or `Left Click` | Flap during flight |
| `P` | Pause or resume |
| `T` | Cycle System / Light / Dark theme |
| `L` | Show or refresh the global leaderboard in online mode |
| `Q`, `Esc`, or `Ctrl-C` | Quit |

Pass through each pipe opening to score. Pipe speed, pipe spacing, opening size, and flight physics stay fixed for the entire run, just like the original game. Scores of 10, 20, 30, and 40 award Bronze, Silver, Gold, and Platinum medals respectively. If the terminal becomes too small, the round is safely suspended; enlarge it and resume when ready.

Retro-style sound effects accompany flaps, points, collisions, and result transitions. They were synthesized from scratch for dbird by [`assets/sounds/generate.py`](assets/sounds/generate.py); provenance details are in [`assets/sounds/NOTICE.md`](assets/sounds/NOTICE.md).

The theme starts in System mode on every launch. On macOS and Windows it follows the current light or dark app appearance; press `T` to choose a daytime Light world, a nighttime Dark world, or return to System. The selection lasts for the current run, and `--no-color` remains the final override for terminal colors.

### Offline and online play

Offline is the default and makes no network requests:

```sh
dbird
```

Online play is an explicit opt-in. Choose a public username with 3-16 ASCII letters, numbers, `_`, or `-`:

```sh
dbird --online BirdPlayer
```

The two modes keep independent best scores. Offline mode continues to use the local high-score file. Online mode uses the cloud score associated with that username; press `L` to see the global top ten and your rank. A private installation credential, the last confirmed cloud score, and any score awaiting retry are kept under dbird's local state directory. If the service is unreachable, gameplay continues and a new best is queued for the next online run.

Connectivity never selects a mode automatically. Internet availability can change during a run, and sending a public username and score should remain a deliberate choice.

The official leaderboard is hosted at [`dbird-leaderboard.leduftw.workers.dev`](https://dbird-leaderboard.leduftw.workers.dev/v1/leaderboard) and is configured automatically in normal builds. The Cloudflare Workers + D1 service lives in [`leaderboard/`](https://github.com/leduftw/dbird/tree/main/leaderboard). Set `DBIRD_LEADERBOARD_URL` only to override the official service for local development or staging:

```sh
DBIRD_LEADERBOARD_URL=http://127.0.0.1:8787 \
  cargo run --release -- --online BirdPlayer
```

See the [leaderboard deployment guide](https://github.com/leduftw/dbird/blob/main/leaderboard/README.md) for local development, deployment, cost notes, and the API's security boundary.

### Gameplay telemetry

Online games share gameplay telemetry with your configured leaderboard service only when you opt in. The first online game asks once, and the answer applies to all profiles in the same dbird state directory. The leaderboard works either way. Offline play never records or sends gameplay telemetry.

With telemetry on, dbird sends one record for each run:

- when the run started, how long it was played (pauses don't count), its score, and whether the bird died or the player quit
- the first 10,000 flaps, with their timing and whether `Space`, `↑`, `W`, `K` or a mouse click caused each one
- the dbird version and operating system, and random IDs for the run and for that launch of the game

Records are linked to your online username. The official leaderboard service adds the country Cloudflare reports when the run is uploaded and never stores your IP address. The records are private to the Cloudflare account. A daily cleanup deletes records received more than a year ago.

A run that can't be uploaded waits next to your online profile for a later online game. The queue keeps the newest 500 runs per profile and retries each run with the original leaderboard service. If you upload a queued run from a different country, the record reflects the country at upload time.

```sh
dbird telemetry        # show the current choice
dbird telemetry on     # share telemetry from online games
dbird telemetry off    # stop sharing and delete unsent runs
```

Turning telemetry off also stops sharing from games already running. A request already in flight can still finish. Setting `DO_NOT_TRACK` to a nonempty value other than `0` or `false` turns telemetry off and skips the question. dbird ignores surrounding whitespace and accepts any capitalization of `false`. The saved choice is kept in `telemetry.json`, in the same state directory as the high score described below.

## Options

```text
Usage: dbird [OPTIONS]
       dbird <COMMAND>

Commands:
  update     Update dbird to the latest release
  telemetry  Show or change whether online games share gameplay telemetry
  version    Print the version
  help       Print this message or the help of the given subcommand(s)

Options:
      --ascii          Use ASCII-only graphics
      --no-color       Disable colored output
      --mute           Disable sound effects
      --seed <NUMBER>  Play the same deterministic course every round
      --online <NAME>  Opt in to the global leaderboard as this username
      --reset-score    Reset the saved offline high score before starting
  -h, --help           Print help
  -V, --version        Print version
```

The `NO_COLOR` variable turns colors off just like `--no-color`, in the game and in the help. Help is colored only in a terminal, and `TERM=dumb` also turns its colors off. Started without an interactive terminal, a bare `dbird` prints its help instead of a game and exits 0. An explicit game option, such as `dbird --mute`, still requires a terminal and exits 1 without one.

High scores are stored outside the repository. On macOS the default is:

```text
~/Library/Application Support/dbird/high-score.json
```

`$XDG_STATE_HOME` takes precedence when it is set. A missing or malformed score file never prevents the game from starting.

## Development

After cloning the repository, run the complete local check suite with:

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

The leaderboard service has its own checks:

```sh
cd leaderboard
npm ci
npm test
npx wrangler d1 migrations apply DB --local
npx wrangler deploy --dry-run
```

The physics and seeded pipe generation are independent from terminal rendering, so gameplay behavior can be tested without driving an interactive terminal.

## License

dbird is released under the [MIT License](LICENSE). The bundled sound effects are original works covered by the same terms; see [`assets/sounds/NOTICE.md`](assets/sounds/NOTICE.md).
