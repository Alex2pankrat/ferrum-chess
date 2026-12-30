//! Deterministic UCI stand-in used by `tools/capture-screenshots.ps1`.
//!
//! Documentation screenshots must not depend on a particular Stockfish build
//! or on how long a real engine takes to think. This tiny program speaks just
//! enough of the UCI protocol for Ferrum Chess's real engine adapter and picks
//! its replies from one fixed legal line, indexed by the number of moves in
//! the latest `position ... moves` command. It is compiled by the capture
//! script into a temporary directory and never shipped with the application.
//!
//! Line played (both sides, 15 plies): 1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5
//! 4. c3 Nf6 5. d3 d6 6. Nbd2 Be6 7. Bb3 Bxb3 8. axb3.
//!
//! The scores and best moves are chosen so the Analysis game review shows the
//! same simple labels and numbers every time (see `tools/README` notes in
//! `docs/DEVELOPMENT.md`): 3. Bc4 is flagged as an inaccuracy with a best-move
//! arrow, most other moves are "Best", and 4. c3 is "Good".
use std::io::{self, BufRead, Write};
use std::thread;
use std::time::Duration;

/// Best move for a position with `0..=14` plies already played.
const BEST: [&str; 15] = [
    "e2e4", "e7e5", "g1f3", "b8c6", "f1b5", "f8c5", "d2d4", "g8f6", "d2d3", "d7d6", "b1d2",
    "c8e6", "c4b3", "e6b3", "a2b3",
];

/// Score in centipawns (White's point of view) reported with that best move.
const CP: [i32; 15] = [25, 30, 30, 30, 35, 30, 20, 20, 25, 25, 30, 30, 40, 25, 25];

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let mut out = io::stdout();
    let mut plies = 0usize;
    for line in stdin.lock().lines() {
        let line = line?;
        if line == "uci" {
            writeln!(out, "id name Scripted Demo UCI\nuciok")?;
        } else if line == "isready" {
            writeln!(out, "readyok")?;
        } else if line == "quit" {
            break;
        } else if line.starts_with("position ") {
            plies = line
                .split_once(" moves ")
                .map(|(_, rest)| rest.split_whitespace().count())
                .unwrap_or(0);
        } else if line.starts_with("go ") {
            let depth = line
                .split_whitespace()
                .skip_while(|t| *t != "depth")
                .nth(1)
                .and_then(|d| d.parse::<u32>().ok())
                .unwrap_or(10);
            let index = plies.min(BEST.len() - 1);
            // A short, fixed think time: long enough for the UI to show its
            // "Thinking…" / "Analyzing…" / "Reviewing game…" states (which the
            // capture script waits on), short enough to keep runs quick.
            thread::sleep(Duration::from_millis(80));
            writeln!(
                out,
                "info depth {depth} score cp {}\nbestmove {}",
                CP[index], BEST[index]
            )?;
        }
        out.flush()?;
    }
    Ok(())
}
