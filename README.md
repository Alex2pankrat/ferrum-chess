# Ferrum Chess

<img src="docs/screenshots/play-stockfish.png" alt="Ferrum Chess — Play vs Stockfish window in the middle of a game" width="840">

**Offline native chess studio in Rust.** Play against Stockfish, play two people at one board, analyse positions and review whole games with the engine, and keep a local history of finished games and saved sessions — in separate native windows. A Windows desktop app built with [iced](https://github.com/iced-rs/iced) and [cozy-chess](https://github.com/niklasf/cozy-chess).

<p>
  <img src="docs/screenshots/local-game.png" alt="Local game window during a Ruy Lopez" width="410">
  <img src="docs/screenshots/analysis-review.png" alt="Analysis window with an engine game review and best-move arrow" width="410">
</p>
<p>
  <img src="docs/screenshots/library-history.png" alt="Library window: saved sessions and completed games" width="410">
  <img src="docs/screenshots/library-settings.png" alt="Library window: appearance and update settings" width="410">
</p>

![Opening the Local game and Analysis windows from the launcher bar](docs/screenshots/windows-demo.gif)

## Highlights

- **Four real windows, one launcher bar.** *Play vs Stockfish*, *Local game*, *Analysis* and *Library* are independent native windows. Every window opens or focuses the others without duplicating them, and each game window owns its game — opening Analysis or Local never interrupts a Stockfish game. Window titles show the live state (`Thinking…`, `Reviewing 4/14`, `Game over · 1-0`, `Clock running`, …).
- **Play vs Stockfish.** Choose a side (before the first move) and search depth, play with click, drag or UCI text input, resign or claim a draw; promotions, checks, legal moves, the last move and engine hints are drawn on the board. Searches run in a local UCI process with a time limit and are cancelled when the position changes or the window closes.
- **Local two-player game.** Its own window, game and optional clocks (3+2, 5+3, 10+0, 15+10), agree a draw or resign with confirmation, threefold and dead-material detection, and automatic archiving when a game finishes.
- **Analysis and game review.** **Copy game to Analysis** sends a Play line to the Analysis window and asks there before replacing existing work. Analyse a position or the whole main line, follow progress and cancel, then click a reviewed move to see the engine's suggested alternative on the board. Engine hints stay in Analysis; nothing there changes a played game.
- **History and saved sessions.** Finished games are archived automatically and listed with result, mode and UTC time; opening one loads it into Analysis. **Save progress** stores unfinished games explicitly, and History resumes them into the matching Play window (opening it if it had been closed).
- **Board and appearance.** Three board themes, two SVG piece sets (Livius, Meridian) and optional coordinates, with a live preview; changes apply immediately in every open window.
- **Quiet and offline.** Only one network request exists: an explicit **Check for updates** against GitHub Releases; nothing runs automatically. The only external program is a local Stockfish binary you provide.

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

Tests run without Stockfish; set `FERRUM_STOCKFISH` to enable the real-engine integration tests. `ferrum-chess --self-test` checks a legal Stockfish reply and PGN round-trip without opening a window. Unit tests also drive a tiny fake UCI process for protocol and cancellation checks, and exercise the multi-window state machine without opening OS windows. Details are in [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## Documentation

- [docs/FEATURES.md](docs/FEATURES.md) — full feature reference, window behaviour, storage, limitations and untested areas.
- [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) — prerequisites, tests, CI and release pipeline, project layout, third-party notices.
- [docs/screenshots/](docs/screenshots/) — the screenshots and the short window demo shown above.

## Licenses

Ferrum Chess's own code is dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE). Stockfish is a separate GPL-3.0-or-later executable, and dependencies, piece sets and fonts carry their own notices — see [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md#licenses-and-third-party-notices).
