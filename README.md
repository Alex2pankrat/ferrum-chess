# Ferrum Chess

<img src="docs/screenshots/play-stockfish.png" alt="Ferrum Chess — Play vs Stockfish screen in the middle of a game" width="840">

**Offline native chess studio in Rust.** Play against Stockfish, play two people at one board, analyse positions and review whole games with the engine, and keep a local history of finished games and saved sessions — through five clearly separated screens in one calm window. A Windows desktop app built with [iced](https://github.com/iced-rs/iced) and [cozy-chess](https://github.com/niklasf/cozy-chess).

<p>
  <img src="docs/screenshots/local-game.png" alt="Local game screen during a Ruy Lopez" width="410">
  <img src="docs/screenshots/analysis-review.png" alt="Analysis screen with an engine game review and best-move arrow" width="410">
</p>
<p>
  <img src="docs/screenshots/library-history.png" alt="Library screen: saved sessions and completed games" width="410">
  <img src="docs/screenshots/settings.png" alt="Settings screen: appearance preview and update checks" width="410">
</p>

![Switching between Play vs Stockfish, Local game, Analysis, Library and Settings in the single window](docs/screenshots/screens-demo.gif)

## Highlights

- **Five distinct screens, one window.** *Play vs Stockfish* (green, ♞), *Local game* (amber, ♟), *Analysis* (steel blue, ♛), *Library* (violet, ▤) and *Settings* (rose, ⌘) are chosen from the top navigation bar. Each screen has its own identity strip — badge, title, one-line purpose and a live status pill — and each board screen repeats its accent in the side panel, which holds only that screen's controls. Switching is instant, and the window title shows the current screen and live state (`Thinking…`, `Reviewing 4/14`, `Game over · 1-0`, `Clock running`, `Checking for updates…`, …).
- **Independent sessions.** Play vs Stockfish, Local game and Analysis each keep their own game, so moving between them never loses a game or interrupts a review. Local game also owns the only clock; Analysis owns the engine hints and game review.
- **Play vs Stockfish.** Choose a side (before the first move) and search depth, play with click, drag or UCI text input, resign or claim a draw; promotions, checks, legal moves, the last move and engine hints are drawn on the board. Searches run in a local UCI process with a time limit and are cancelled when you leave the screen, change the position or close the window.
- **Local two-player game.** Its own game and optional clocks (3+2, 5+3, 10+0, 15+10), agree a draw or resign with confirmation, threefold and dead-material detection, and automatic archiving when a game finishes.
- **Analysis and game review.** **Copy game to Analysis** switches to the Analysis screen with the current Play line and asks there, in a clear Replace/Cancel prompt, before replacing existing work. Analyse a position or the whole main line, follow progress and cancel, then click a reviewed move to see the engine's suggested alternative on the board. Nothing done in Analysis changes a played game.
- **History and saved sessions.** The Library screen lists completed games (archived automatically with result, mode and UTC time) and saved sessions; opening a game switches to Analysis, and resuming a session switches to the matching Play screen (Stockfish or Local), leaving the other screens untouched. **Save progress** stores unfinished games explicitly.
- **Settings and offline use.** The Settings screen holds three board themes, two SVG piece sets (Livius, Meridian), optional coordinates with a live preview, and the manual update check; appearance changes are saved locally and apply immediately on every screen. The only network request is an explicit **Check for updates** against GitHub Releases; the only external program is a local Stockfish binary you provide.

## Download

Windows packages are published on the [Releases page](https://github.com/Alex2pankrat/ferrum-chess/releases): an MSI installer and a portable package. The MSI is unsigned and may trigger SmartScreen. Stockfish is a separate executable: put `stockfish.exe` next to the app or on `PATH`, or set `FERRUM_STOCKFISH` (see [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md)).

## Build and run

Install a current stable Rust toolchain with `rustfmt` and `clippy`, then:

```sh
cargo build --release
cargo run --release
```

`Cargo.lock` is committed, so a clean checkout resolves the same dependency versions. iced and rfd may need extra native libraries on Linux (listed in [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md)); the release pipeline targets Windows x86-64.

## Tests

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

Tests run without Stockfish; set `FERRUM_STOCKFISH` to enable the real-engine integration tests. `ferrum-chess --self-test` checks a legal Stockfish reply and PGN round-trip without opening a window. Unit tests also drive a tiny fake UCI process for protocol and cancellation checks, and exercise the screen state machine without opening OS windows. Details are in [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## Documentation

- [docs/FEATURES.md](docs/FEATURES.md) — full feature reference, screen behaviour, storage, limitations and untested areas.
- [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) — prerequisites, tests, CI and release pipeline, project layout, third-party notices.
- [docs/screenshots/](docs/screenshots/) — the screenshots and the short screen-switching demo shown above.

## Licenses

Ferrum Chess's own code is dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE). Stockfish is a separate GPL-3.0-or-later executable, and dependencies, piece sets and fonts carry their own notices — see [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md#licenses-and-third-party-notices).
