//! Iced MVU application and interactive board.
use crate::preferences::{BoardTheme, PieceSet, Preferences};
use cozy_chess::{Color as Side, Piece as Role, Square};
use ferrum_chess::{
    archive::{self, Entry as ArchiveEntry},
    clock::{Clock, Preset as ClockPreset},
    engine::{self, Analysis},
    game::Game,
    report::{self, GameReport},
    session::{self, Entry as SessionEntry, GameMode as SessionMode, Session},
    updates::{self, UpdateStatus},
};
use iced::{
    futures::channel::oneshot,
    mouse,
    widget::{
        button,
        canvas::{self, Canvas, Frame, Geometry, Path, Stroke},
        checkbox, column, container, pick_list, responsive, row, scrollable, svg, text, text_input,
    },
    Color, Element, Length, Point, Rectangle, Renderer, Size, Subscription, Task, Theme,
};
use std::{
    fmt,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

pub fn run() -> iced::Result {
    iced::application(App::default, App::update, App::view)
        .title("Ferrum Chess")
        .subscription(App::subscription)
        .theme(Theme::custom(
            "Ferrum",
            iced::theme::Palette {
                background: Color::from_rgb8(20, 25, 27),
                text: Color::from_rgb8(235, 238, 229),
                primary: Color::from_rgb8(142, 181, 123),
                success: Color::from_rgb8(142, 181, 123),
                warning: Color::from_rgb8(226, 182, 98),
                danger: Color::from_rgb8(202, 100, 96),
            },
        ))
        .window(iced::window::Settings {
            size: Size::new(1200.0, 800.0),
            min_size: Some(Size::new(520.0, 500.0)),
            icon: iced::window::icon::from_rgba(
                include_bytes!("../assets/ferrum-icon.rgba").to_vec(),
                64,
                64,
            )
            .ok(),
            ..iced::window::Settings::default()
        })
        .run()
}

const DEPTH_OPTIONS: [u32; 7] = [4, 6, 8, 10, 12, 14, 16];

/// The kind of game played in the Play workspace. Each kind owns its own session,
/// so switching between them never discards an ongoing game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlayKind {
    Stockfish,
    Local,
}
impl fmt::Display for PlayKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Stockfish => "Play Stockfish",
            Self::Local => "Local game",
        })
    }
}
impl PlayKind {
    fn label(self) -> &'static str {
        match self {
            Self::Stockfish => "Stockfish",
            Self::Local => "Local",
        }
    }
    fn session_mode(self) -> SessionMode {
        match self {
            Self::Stockfish => SessionMode::Stockfish,
            Self::Local => SessionMode::Local,
        }
    }
    fn from_session_mode(mode: SessionMode) -> Self {
        match mode {
            SessionMode::Stockfish => Self::Stockfish,
            SessionMode::Local => Self::Local,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Player {
    White,
    Black,
}
impl fmt::Display for Player {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}
impl Player {
    fn side(self) -> Side {
        match self {
            Self::White => Side::White,
            Self::Black => Side::Black,
        }
    }
    fn from_side(side: Side) -> Self {
        match side {
            Side::White => Self::White,
            Side::Black => Self::Black,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Promotion {
    Queen,
    Rook,
    Bishop,
    Knight,
}
impl fmt::Display for Promotion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}
impl Promotion {
    fn role(self) -> Role {
        match self {
            Self::Queen => Role::Queen,
            Self::Rook => Role::Rook,
            Self::Bishop => Role::Bishop,
            Self::Knight => Role::Knight,
        }
    }
}

/// A prompt that must be answered before the board accepts another action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confirmation {
    Resign(Side),
    AgreeDraw,
    /// Copying the current Play game into Analysis would discard Analysis work.
    ReplaceAnalysis,
}

/// Top-level destinations. `Play` and `Analysis` show a board; `History` and
/// `Settings` are listings and never own a game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Workspace {
    Play,
    Analysis,
    History,
    Settings,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelTab {
    Moves,
    Actions,
    Position,
}

/// One Play game (Stockfish or local). `game` is the position on the board;
/// while reviewing, `review` holds the full line and `game` is an earlier ply.
#[derive(Debug, Clone)]
struct PlaySession {
    game: Game,
    review: Option<Game>,
    player: Player,
    flipped: bool,
    depth: u32,
    clock: Clock,
    last_archived_pgn: Option<String>,
}
impl Default for PlaySession {
    fn default() -> Self {
        Self {
            game: Game::default(),
            review: None,
            player: Player::White,
            flipped: false,
            depth: 10,
            clock: Clock::default(),
            last_archived_pgn: None,
        }
    }
}
impl PlaySession {
    fn full_game(&self) -> &Game {
        self.review.as_ref().unwrap_or(&self.game)
    }
    fn is_reviewing(&self) -> bool {
        self.review.is_some()
    }
    /// True while the game is still the untouched standard starting position.
    fn is_unstarted(&self) -> bool {
        self.review.is_none()
            && self.game.moves().is_empty()
            && !self.game.is_game_over()
            && self.game.initial_fen() == Game::default().fen()
    }
}

/// The Play workspace: a Stockfish session and a local session, one of which is active.
#[derive(Debug, Clone)]
struct PlayWorkspace {
    active: PlayKind,
    stockfish: PlaySession,
    local: PlaySession,
}
impl Default for PlayWorkspace {
    fn default() -> Self {
        Self {
            active: PlayKind::Stockfish,
            stockfish: PlaySession::default(),
            local: PlaySession::default(),
        }
    }
}
impl PlayWorkspace {
    fn session(&self, kind: PlayKind) -> &PlaySession {
        match kind {
            PlayKind::Stockfish => &self.stockfish,
            PlayKind::Local => &self.local,
        }
    }
    fn session_mut(&mut self, kind: PlayKind) -> &mut PlaySession {
        match kind {
            PlayKind::Stockfish => &mut self.stockfish,
            PlayKind::Local => &mut self.local,
        }
    }
    fn active_session(&self) -> &PlaySession {
        self.session(self.active)
    }
    fn active_session_mut(&mut self) -> &mut PlaySession {
        self.session_mut(self.active)
    }
}

/// The Analysis workspace owns its line, cursor, engine depth and game review.
#[derive(Debug, Clone)]
struct AnalysisSession {
    game: Game,
    review: Option<Game>,
    report: Option<GameReport>,
    flipped: bool,
    depth: u32,
}
impl Default for AnalysisSession {
    fn default() -> Self {
        Self {
            game: Game::default(),
            review: None,
            report: None,
            flipped: false,
            depth: 10,
        }
    }
}
impl AnalysisSession {
    fn full_game(&self) -> &Game {
        self.review.as_ref().unwrap_or(&self.game)
    }
    fn is_reviewing(&self) -> bool {
        self.review.is_some()
    }
    /// True when copying a Play game over would discard analysis work.
    fn has_content(&self) -> bool {
        self.report.is_some()
            || self.review.is_some()
            || !self.game.moves().is_empty()
            || self.game.initial_fen() != Game::default().fen()
    }
}

struct App {
    workspace: Workspace,
    play: PlayWorkspace,
    analysis: AnalysisSession,
    preferences: Preferences,
    panel_tab: PanelTab,
    // Interaction state of the board currently on screen. Never survives a switch.
    selected: Option<Square>,
    pending_promotion: Option<(Square, Square)>,
    confirmation: Option<Confirmation>,
    // The single engine/review task that may run for the displayed workspace.
    busy: bool,
    search_cancel: Option<Arc<AtomicBool>>,
    report_progress: Option<Arc<AtomicUsize>>,
    generation: u64,
    hint: Option<Analysis>,
    notice: String,
    move_input: String,
    fen_input: String,
    // History listing.
    archive_dir: Option<std::path::PathBuf>,
    archive_entries: Vec<ArchiveEntry>,
    archive_error: Option<String>,
    history_warning: Option<String>,
    session_dir: Option<std::path::PathBuf>,
    session_entries: Vec<SessionEntry>,
    session_warning: Option<String>,
    pending_resume: Option<usize>,
    // Settings.
    settings_error: Option<String>,
    update_checking: bool,
    update_status: Option<Result<UpdateStatus, String>>,
}
impl Default for App {
    fn default() -> Self {
        Self {
            workspace: Workspace::Play,
            play: PlayWorkspace::default(),
            analysis: AnalysisSession::default(),
            preferences: Preferences::load(),
            panel_tab: PanelTab::Moves,
            selected: None,
            pending_promotion: None,
            confirmation: None,
            busy: false,
            search_cancel: None,
            report_progress: None,
            generation: 0,
            hint: None,
            notice: "Choose a piece to see legal moves".into(),
            move_input: String::new(),
            fen_input: String::new(),
            archive_dir: if cfg!(test) {
                None
            } else {
                archive::default_directory()
            },
            archive_entries: Vec::new(),
            archive_error: None,
            history_warning: None,
            session_dir: if cfg!(test) {
                None
            } else {
                session::default_directory()
            },
            session_entries: Vec::new(),
            session_warning: None,
            pending_resume: None,
            settings_error: None,
            update_checking: false,
            update_status: None,
        }
    }
}
#[derive(Debug, Clone)]
enum Message {
    Click(Square),
    Drag(Square, Square),
    PlayKind(PlayKind),
    Player(Player),
    Depth(u32),
    Promote(Promotion),
    CancelPromotion,
    Navigate(Workspace),
    Panel(PanelTab),
    CopyToAnalysis,
    OpenArchived(usize),
    SaveSession,
    RequestResume(usize),
    CancelResume,
    ConfirmResume,
    BoardTheme(BoardTheme),
    PieceSet(PieceSet),
    Coordinates(bool),
    MoveTextChanged(String),
    SubmitMove,
    FenChanged(String),
    LoadFen,
    CopyFen,
    RequestResign,
    RequestDraw,
    ConfirmResult,
    CancelResult,
    ClaimRepetition,
    ClockPreset(ClockPreset),
    ClockToggle,
    ClockTick,
    CheckUpdates,
    UpdateChecked(Result<UpdateStatus, String>),
    OpenRelease,
    BrowserOpened(Result<(), String>),
    Review(usize),
    Flip,
    New,
    Reset,
    Undo,
    Analyze,
    AnalyzeGame,
    CancelAnalysis,
    ReportTick,
    ReportMove(usize),
    Report(u64, Result<GameReport, String>),
    Engine(u64, Result<Analysis, String>),
    Open,
    Save,
    Opened(Result<Option<Box<Game>>, String>),
    Saved(Result<bool, String>),
}

fn worker<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
) -> impl std::future::Future<Output = Result<T, String>> {
    let (send, recv) = oneshot::channel();
    let _ = std::thread::Builder::new()
        .name("ferrum-worker".into())
        .spawn(move || {
            let _ = send.send(job());
        });
    async move {
        recv.await
            .map_err(|_| "Background task terminated unexpectedly".to_owned())
    }
}

impl App {
    // ----- state accessors: both the board and the side panel read these -----

    fn in_play(&self) -> bool {
        self.workspace == Workspace::Play
    }
    fn in_analysis(&self) -> bool {
        self.workspace == Workspace::Analysis
    }
    fn is_local(&self) -> bool {
        self.in_play() && self.play.active == PlayKind::Local
    }
    fn is_stockfish(&self) -> bool {
        self.in_play() && self.play.active == PlayKind::Stockfish
    }
    fn is_board_workspace(&self) -> bool {
        matches!(self.workspace, Workspace::Play | Workspace::Analysis)
    }
    /// The position currently shown on the board of the displayed workspace.
    fn game(&self) -> &Game {
        match self.workspace {
            Workspace::Analysis => &self.analysis.game,
            _ => &self.play.active_session().game,
        }
    }
    /// The full line while an earlier ply is being reviewed.
    fn review(&self) -> Option<&Game> {
        match self.workspace {
            Workspace::Analysis => self.analysis.review.as_ref(),
            _ => self.play.active_session().review.as_ref(),
        }
    }
    fn full_game(&self) -> &Game {
        self.review().unwrap_or_else(|| self.game())
    }
    fn depth(&self) -> u32 {
        match self.workspace {
            Workspace::Analysis => self.analysis.depth,
            _ => self.play.active_session().depth,
        }
    }
    fn flipped(&self) -> bool {
        match self.workspace {
            Workspace::Analysis => self.analysis.flipped,
            _ => self.play.active_session().flipped,
        }
    }
    fn current_ply(&self) -> usize {
        self.game().moves().len()
    }
    fn total_plies(&self) -> usize {
        self.full_game().moves().len()
    }
    fn game_and_review_mut(&mut self) -> (&mut Game, &mut Option<Game>) {
        match self.workspace {
            Workspace::Analysis => (&mut self.analysis.game, &mut self.analysis.review),
            _ => {
                let session = self.play.active_session_mut();
                (&mut session.game, &mut session.review)
            }
        }
    }

    // ----- task and interaction lifetime -----

    /// Cancel any in-flight engine search or game review and drop position hints.
    fn cancel_tasks(&mut self) {
        if let Some(cancel) = self.search_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.generation = self.generation.wrapping_add(1);
        self.busy = false;
        self.report_progress = None;
        self.hint = None;
    }
    /// Drop per-move interaction state; used on every board edit and transition.
    fn clear_interaction(&mut self) {
        self.selected = None;
        self.pending_promotion = None;
        self.confirmation = None;
    }
    fn invalidate(&mut self) {
        self.cancel_tasks();
        self.clear_interaction();
    }
    fn subscription(&self) -> Subscription<Message> {
        let report = if self.report_progress.is_some() {
            iced::time::every(Duration::from_millis(300)).map(|_| Message::ReportTick)
        } else {
            Subscription::none()
        };
        let clock = if self.in_play() && self.play.local.clock.running_side().is_some() {
            iced::time::every(Duration::from_millis(200)).map(|_| Message::ClockTick)
        } else {
            Subscription::none()
        };
        Subscription::batch([report, clock])
    }
    fn sync_clock(&mut self) {
        if !self.is_local() || self.play.local.is_reviewing() || self.play.local.game.is_game_over()
        {
            self.play.local.clock.pause();
            return;
        }
        if let Some(side) = self.play.local.clock.sync(Instant::now()) {
            if self.play.local.game.flag(side).is_ok() {
                self.invalidate();
                self.notice = format!(
                    "{side:?} ran out of time. Result: {}",
                    self.play.local.game.result()
                );
            }
        }
    }
    fn clock_allows_move(&self) -> bool {
        !self.is_local()
            || !self.play.local.clock.enabled()
            || self.play.local.clock.running_side()
                == Some(self.play.local.game.position.side_to_move())
    }
    fn clock_after_move(&mut self, moved: Side) {
        if self.is_local() {
            let local = &mut self.play.local;
            local.clock.completed_move(moved, Instant::now());
            if local.game.is_game_over() {
                local.clock.pause();
            }
        }
    }

    // ----- workspaces and transitions -----

    /// Switch to another workspace. Pausing, cancelling and clearing happen here
    /// so no per-move state or background task can leak between workspaces.
    fn show_workspace(&mut self, workspace: Workspace) -> Task<Message> {
        if workspace == self.workspace {
            return Task::none();
        }
        self.play.local.clock.pause();
        self.invalidate();
        self.pending_resume = None;
        self.panel_tab = PanelTab::Moves;
        self.workspace = workspace;
        match workspace {
            Workspace::Play => self.enter_play(),
            Workspace::Analysis => {
                self.enter_analysis();
                Task::none()
            }
            Workspace::History => {
                self.reload_archive();
                self.reload_sessions();
                Task::none()
            }
            Workspace::Settings => Task::none(),
        }
    }
    /// Entering Play: resume the engine if it is its turn, otherwise state whose move it is.
    fn enter_play(&mut self) -> Task<Message> {
        if self.play.active_session().is_reviewing() {
            let total = self.total_plies();
            self.notice = format!(
                "Reviewing move {} of {total} — return to the latest move to play",
                self.current_ply()
            );
            return Task::none();
        }
        let task = self.maybe_search();
        if !self.busy && !self.game().is_game_over() {
            self.notice = format!("{:?} to move", self.game().position.side_to_move());
        }
        task
    }
    fn enter_analysis(&mut self) {
        self.notice = if self.analysis.is_reviewing() {
            format!(
                "Reviewing move {} of {} — return to the latest move to continue",
                self.current_ply(),
                self.total_plies()
            )
        } else if self.analysis.game.is_game_over() {
            format!(
                "Analysis board — game over ({})",
                self.analysis.game.result()
            )
        } else {
            format!(
                "Analysis board — {:?} to move",
                self.analysis.game.position.side_to_move()
            )
        };
    }
    /// Switch between the Stockfish and Local sessions inside Play.
    fn switch_play_kind(&mut self, kind: PlayKind) -> Task<Message> {
        if !self.in_play() || kind == self.play.active {
            return Task::none();
        }
        self.play.local.clock.pause();
        self.invalidate();
        self.play.active = kind;
        self.enter_play()
    }
    /// Explicitly copy the active Play line into the Analysis workspace.
    fn copy_to_analysis(&mut self) -> Task<Message> {
        if !self.in_play() {
            return Task::none();
        }
        let session = self.play.active_session();
        let game = session.full_game().clone();
        let flipped = session.flipped;
        self.play.local.clock.pause();
        self.invalidate();
        self.pending_resume = None;
        self.panel_tab = PanelTab::Moves;
        self.workspace = Workspace::Analysis;
        self.analysis.game = game;
        self.analysis.review = None;
        self.analysis.report = None;
        self.analysis.flipped = flipped;
        self.notice = "Game copied to Analysis — this workspace is separate from Play".into();
        Task::none()
    }
    /// Move the board cursor to `ply` of the current full line.
    fn review_ply(&mut self, ply: usize) -> bool {
        if !self.is_board_workspace() {
            return false;
        }
        self.play.local.clock.pause();
        let full_game = self.full_game().clone();
        let Some(position) = full_game.at_ply(ply) else {
            return false;
        };
        let total = full_game.moves().len();
        self.invalidate();
        let (game, review) = self.game_and_review_mut();
        *game = position;
        *review = (ply < total).then_some(full_game);
        self.notice = if ply < total {
            format!("Reviewing move {ply} of {total} — return to the latest move to play")
        } else {
            "Latest position".into()
        };
        true
    }

    // ----- engine and game review tasks -----

    fn analyze_game(&mut self) -> Task<Message> {
        if !self.in_analysis() {
            return Task::none();
        }
        if self.busy || self.pending_promotion.is_some() || self.confirmation.is_some() {
            self.notice =
                "Finish the current move or wait for the engine before reviewing the game".into();
            return Task::none();
        }
        let game = self.analysis.full_game().clone();
        if game.moves().is_empty() {
            self.notice = "Play or load a game before analyzing it".into();
            return Task::none();
        }
        self.invalidate();
        self.analysis.report = None;
        self.busy = true;
        self.notice = "Analyzing every position with Stockfish…".into();
        let generation = self.generation;
        let depth = self.analysis.depth;
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicUsize::new(0));
        self.search_cancel = Some(Arc::clone(&cancel));
        self.report_progress = Some(Arc::clone(&progress));
        Task::perform(
            worker(move || report::analyze_game_with_cancel(&game, depth, cancel, progress)),
            move |result| Message::Report(generation, result.and_then(std::convert::identity)),
        )
    }
    fn search(&mut self) -> Task<Message> {
        if !self.is_board_workspace() || self.is_local() {
            return Task::none();
        }
        if self.game().is_game_over() {
            self.notice = format!("Game over: {}", self.game().result());
            return Task::none();
        }
        let fen = self.game().initial_fen();
        let moves = self.game().uci_moves();
        let depth = self.depth();
        let generation = self.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.busy = true;
        self.notice = if self.in_analysis() {
            "Analyzing position…".into()
        } else {
            "Stockfish is thinking…".into()
        };
        self.search_cancel = Some(Arc::clone(&cancel));
        Task::perform(
            worker(move || engine::analyze_history_with_cancel(fen, moves, depth, cancel)),
            move |result| Message::Engine(generation, result.and_then(std::convert::identity)),
        )
    }
    fn maybe_search(&mut self) -> Task<Message> {
        if !self.is_board_workspace() {
            return Task::none();
        }
        if self.game().is_game_over() {
            self.notice = format!("Game over: {}", self.game().result());
            return Task::none();
        }
        if self.in_analysis() {
            return self.search();
        }
        if self.is_stockfish() {
            let session = &self.play.stockfish;
            if session.review.is_none()
                && session.game.position.side_to_move() != session.player.side()
            {
                return self.search();
            }
        }
        Task::none()
    }
    fn move_piece(&mut self, from: Square, to: Square) -> Task<Message> {
        if self.busy
            || !self.is_board_workspace()
            || !self.clock_allows_move()
            || self.pending_promotion.is_some()
            || self.confirmation.is_some()
            || self.game().is_game_over()
            || self.review().is_some()
            || (self.is_stockfish()
                && self.game().position.side_to_move() != self.play.stockfish.player.side())
        {
            return Task::none();
        }
        let promotes = self.game().position.piece_on(from) == Some(Role::Pawn)
            && (to.to_string().ends_with('8') || to.to_string().ends_with('1'))
            && self.game().legal_targets(from).contains(&to);
        if promotes {
            self.pending_promotion = Some((from, to));
            self.notice = "Choose a piece for your pawn".into();
            return Task::none();
        }
        self.finish_move(from, to, Role::Queen)
    }
    fn finish_move(&mut self, from: Square, to: Square, promotion: Role) -> Task<Message> {
        let was_over = self.game().is_game_over();
        self.sync_clock();
        if !was_over && self.game().is_game_over() {
            // The clock flagged during sync_clock, which already reported the result.
            return Task::none();
        }
        if self.game().is_game_over() || !self.clock_allows_move() {
            self.notice = "Start the clock before moving".into();
            return Task::none();
        }
        let moved = self.game().position.side_to_move();
        match self.game_and_review_mut().0.play(from, to, promotion) {
            Ok(()) => {
                self.clock_after_move(moved);
                match self.workspace {
                    Workspace::Analysis => {
                        self.analysis.review = None;
                        self.analysis.report = None;
                    }
                    _ => self.play.active_session_mut().review = None,
                }
                self.invalidate();
                self.notice = format!("{:?} to move", self.game().position.side_to_move());
                self.maybe_search()
            }
            Err(_) => {
                self.selected = (self.game().position.color_on(to)
                    == Some(self.game().position.side_to_move()))
                .then_some(to);
                Task::none()
            }
        }
    }
    fn archive_finished(&mut self) {
        if !self.in_play() || self.play.active_session().is_reviewing() {
            return;
        }
        if !self.play.active_session().game.is_game_over() {
            self.play.active_session_mut().last_archived_pgn = None;
            return;
        }
        let pgn = self.play.active_session().game.to_pgn();
        if self.play.active_session().last_archived_pgn.as_deref() == Some(pgn.as_str()) {
            return;
        }
        let Some(dir) = self.archive_dir.clone() else {
            if !cfg!(test) {
                self.archive_error = Some("Game history directory is unavailable".into());
            }
            return;
        };
        let mode = self.play.active.label();
        match archive::save(&dir, &self.play.active_session().game, mode) {
            Ok(()) => {
                self.play.active_session_mut().last_archived_pgn = Some(pgn);
                self.archive_error = None;
            }
            Err(error) => self.archive_error = Some(error),
        }
    }
    fn reload_archive(&mut self) {
        match self
            .archive_dir
            .as_ref()
            .ok_or_else(|| "Game history directory is unavailable".to_owned())
            .and_then(|dir| archive::load(dir))
        {
            Ok((entries, skipped)) => {
                self.archive_entries = entries;
                self.history_warning =
                    (skipped > 0).then(|| format!("{skipped} history record(s) could not be read"));
            }
            Err(error) => self.history_warning = Some(error),
        }
    }
    fn reload_sessions(&mut self) {
        match self
            .session_dir
            .as_ref()
            .ok_or_else(|| "Session directory is unavailable".to_owned())
            .and_then(|dir| session::load(dir))
        {
            Ok((entries, skipped)) => {
                self.session_entries = entries;
                self.session_warning =
                    (skipped > 0).then(|| format!("{skipped} saved session(s) could not be read"));
            }
            Err(error) => self.session_warning = Some(error),
        }
    }
    fn save_preferences(&mut self) {
        self.settings_error = self.preferences.save().err();
    }
    fn update(&mut self, message: Message) -> Task<Message> {
        self.sync_clock();
        self.archive_finished();
        let task = self.handle_message(message);
        self.archive_finished();
        task
    }
    fn handle_message(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Click(square) => {
                if self.busy
                    || !self.is_board_workspace()
                    || !self.clock_allows_move()
                    || self.pending_promotion.is_some()
                    || self.confirmation.is_some()
                    || self.game().is_game_over()
                    || self.review().is_some()
                    || (self.is_stockfish()
                        && self.game().position.side_to_move() != self.play.stockfish.player.side())
                {
                    return Task::none();
                }
                if let Some(from) = self.selected.filter(|from| *from != square) {
                    return self.move_piece(from, square);
                }
                self.selected = (self.game().position.color_on(square)
                    == Some(self.game().position.side_to_move()))
                .then_some(square);
            }
            Message::Drag(from, to) => return self.move_piece(from, to),
            Message::PlayKind(kind) => return self.switch_play_kind(kind),
            Message::Player(player) => {
                if !self.is_stockfish() {
                    return Task::none();
                }
                let session = &self.play.stockfish;
                if session.player == player {
                    // Re-selecting the current side is not a request to reset the game.
                    return Task::none();
                }
                if !session.is_unstarted() {
                    self.notice = "Start a new game before changing sides".into();
                    return Task::none();
                }
                self.invalidate();
                let session = &mut self.play.stockfish;
                session.player = player;
                session.flipped = player == Player::Black;
                session.game = Game::default();
                session.review = None;
                session.clock.reset();
                session.last_archived_pgn = None;
                self.notice = format!("New game — you play {player}");
                return self.maybe_search();
            }
            Message::Depth(depth) => {
                if !self.is_board_workspace() || !(1..=32).contains(&depth) {
                    return Task::none();
                }
                if self.depth() == depth {
                    return Task::none();
                }
                match self.workspace {
                    Workspace::Analysis => {
                        self.analysis.depth = depth;
                        // A review computed at another depth no longer describes this workspace.
                        self.analysis.report = None;
                    }
                    _ => self.play.active_session_mut().depth = depth,
                }
                self.cancel_tasks();
                return self.maybe_search();
            }
            Message::Promote(p) => {
                if let Some((from, to)) = self.pending_promotion.take() {
                    return self.finish_move(from, to, p.role());
                }
            }
            Message::CancelPromotion => {
                self.pending_promotion = None;
                self.selected = None;
                self.notice = "Promotion cancelled".into();
            }
            Message::Navigate(workspace) => return self.show_workspace(workspace),
            Message::Panel(tab) => self.panel_tab = tab,
            Message::CopyToAnalysis => {
                if !self.in_play() {
                    self.notice = "Switch to Play to copy a game into Analysis".into();
                    return Task::none();
                }
                if self.pending_promotion.is_some() || self.confirmation.is_some() {
                    self.notice = "Finish the current prompt before copying to Analysis".into();
                    return Task::none();
                }
                if self.analysis.has_content() {
                    self.confirmation = Some(Confirmation::ReplaceAnalysis);
                    self.notice =
                        "Confirm replacing the Analysis board with this game, or cancel".into();
                    return Task::none();
                }
                return self.copy_to_analysis();
            }
            Message::OpenArchived(index) => {
                let Some(entry) = self.archive_entries.get(index).cloned() else {
                    return Task::none();
                };
                match Game::from_pgn(entry.pgn.as_bytes()) {
                    Ok(game) => {
                        self.play.local.clock.pause();
                        self.invalidate();
                        self.pending_resume = None;
                        self.panel_tab = PanelTab::Moves;
                        self.workspace = Workspace::Analysis;
                        self.analysis.game = game;
                        self.analysis.review = None;
                        self.analysis.report = None;
                        self.notice = "Archived game loaded for analysis".into();
                    }
                    Err(error) => {
                        self.history_warning = Some(format!("Cannot open saved game: {error}"));
                    }
                }
            }
            Message::SaveSession => {
                if !self.in_play() {
                    return Task::none();
                }
                let kind = self.play.active;
                let session_state = self.play.active_session();
                let session = Session {
                    game: session_state.full_game().clone(),
                    mode: kind.session_mode(),
                    player: session_state.player.side(),
                    flipped: session_state.flipped,
                    depth: session_state.depth,
                };
                let result = self
                    .session_dir
                    .as_ref()
                    .ok_or_else(|| "Session directory is unavailable".to_owned())
                    .and_then(|dir| session::save(dir, &session));
                match result {
                    Ok(()) => {
                        self.session_warning = None;
                        self.notice = "Progress saved locally. Clock times are not saved.".into();
                    }
                    Err(error) => {
                        self.session_warning = Some(error.clone());
                        self.notice = error;
                    }
                }
            }
            Message::RequestResume(index) => {
                if self.workspace == Workspace::History && index < self.session_entries.len() {
                    self.pending_resume = Some(index);
                }
            }
            Message::CancelResume => self.pending_resume = None,
            Message::ConfirmResume => {
                let Some(entry) = self
                    .pending_resume
                    .take()
                    .and_then(|index| self.session_entries.get(index).cloned())
                else {
                    return Task::none();
                };
                self.play.local.clock.pause();
                self.invalidate();
                let kind = PlayKind::from_session_mode(entry.session.mode);
                let session = self.play.session_mut(kind);
                session.game = entry.session.game;
                session.review = None;
                session.player = Player::from_side(entry.session.player);
                session.flipped = entry.session.flipped;
                session.depth = entry.session.depth;
                session.clock = Clock::default();
                session.last_archived_pgn = None;
                self.play.active = kind;
                self.workspace = Workspace::Play;
                self.panel_tab = PanelTab::Moves;
                self.notice = "Session restored; clock is off".into();
                return self.maybe_search();
            }
            Message::BoardTheme(theme) => {
                self.preferences.board = theme;
                self.save_preferences();
            }
            Message::PieceSet(set) => {
                self.preferences.pieces = set;
                self.save_preferences();
            }
            Message::Coordinates(value) => {
                self.preferences.coordinates = value;
                self.save_preferences();
            }
            Message::MoveTextChanged(value) => self.move_input = value,
            Message::SubmitMove => {
                if self.busy
                    || !self.is_board_workspace()
                    || !self.clock_allows_move()
                    || self.pending_promotion.is_some()
                    || self.confirmation.is_some()
                    || self.review().is_some()
                    || self.game().is_game_over()
                    || (self.is_stockfish()
                        && self.game().position.side_to_move() != self.play.stockfish.player.side())
                {
                    self.notice = "Cannot move right now".into();
                    return Task::none();
                }
                let input = self.move_input.trim().to_ascii_lowercase();
                if !input.is_ascii() || !(input.len() == 4 || input.len() == 5) {
                    self.notice = "Enter a move like e2e4 or e7e8q".into();
                    return Task::none();
                }
                let from = input.get(..2).and_then(|v| v.parse::<Square>().ok());
                let to = input.get(2..4).and_then(|v| v.parse::<Square>().ok());
                if let (Some(from), Some(to)) = (from, to) {
                    if input.len() == 4 && self.game().legal_targets(from).contains(&to) {
                        self.move_input.clear();
                        return self.move_piece(from, to);
                    }
                    if input.len() == 5 {
                        let was_over = self.game().is_game_over();
                        self.sync_clock();
                        if !was_over && self.game().is_game_over() {
                            return Task::none();
                        }
                        if self.game().is_game_over() || !self.clock_allows_move() {
                            self.notice = "Start the clock before moving".into();
                            return Task::none();
                        }
                        let moved = self.game().position.side_to_move();
                        match self.game_and_review_mut().0.play_uci(&input) {
                            Ok(()) => {
                                self.clock_after_move(moved);
                                self.move_input.clear();
                                match self.workspace {
                                    Workspace::Analysis => {
                                        self.analysis.review = None;
                                        self.analysis.report = None;
                                    }
                                    _ => self.play.active_session_mut().review = None,
                                }
                                self.invalidate();
                                self.notice =
                                    format!("{:?} to move", self.game().position.side_to_move());
                                return self.maybe_search();
                            }
                            Err(error) => self.notice = error,
                        }
                    } else {
                        self.notice = "Illegal move".into();
                    }
                } else {
                    self.notice = "Enter a move like e2e4 or e7e8q".into();
                }
            }
            Message::FenChanged(value) => self.fen_input = value,
            Message::LoadFen => match Game::from_fen(&self.fen_input) {
                Ok(game) => {
                    if !self.is_board_workspace() {
                        return Task::none();
                    }
                    self.invalidate();
                    match self.workspace {
                        Workspace::Analysis => {
                            self.analysis.game = game;
                            self.analysis.review = None;
                            self.analysis.report = None;
                        }
                        _ => {
                            let session = self.play.active_session_mut();
                            session.clock.reset();
                            session.game = game;
                            session.review = None;
                            session.last_archived_pgn = None;
                        }
                    }
                    self.notice = "FEN loaded as a new game".into();
                    return self.maybe_search();
                }
                Err(error) => self.notice = error,
            },
            Message::CopyFen => {
                self.notice = "Position FEN copied".into();
                return iced::clipboard::write(self.game().fen());
            }
            Message::RequestResign | Message::RequestDraw => {
                if !self.in_play()
                    || self.busy
                    || self.pending_promotion.is_some()
                    || self.confirmation.is_some()
                    || self.review().is_some()
                    || self.game().is_game_over()
                {
                    self.notice = "Cannot end the game right now".into();
                } else if matches!(message, Message::RequestDraw) {
                    if self.is_local() {
                        self.confirmation = Some(Confirmation::AgreeDraw);
                    }
                } else {
                    let side = if self.is_stockfish() {
                        self.play.stockfish.player.side()
                    } else {
                        self.game().position.side_to_move()
                    };
                    self.confirmation = Some(Confirmation::Resign(side));
                }
            }
            Message::CancelResult => self.confirmation = None,
            Message::ConfirmResult => {
                let Some(action) = self.confirmation.take() else {
                    return Task::none();
                };
                let result = match action {
                    Confirmation::ReplaceAnalysis => return self.copy_to_analysis(),
                    Confirmation::Resign(side) if self.in_play() => {
                        self.play.active_session_mut().game.resign(side)
                    }
                    Confirmation::AgreeDraw if self.in_play() => {
                        self.play.active_session_mut().game.agree_draw()
                    }
                    _ => return Task::none(),
                };
                match result {
                    Ok(()) => {
                        self.play.local.clock.pause();
                        self.invalidate();
                        self.notice = format!("Game over: {}", self.game().result());
                    }
                    Err(error) => self.notice = error,
                }
            }
            Message::ClaimRepetition => {
                if !self.in_play()
                    || self.busy
                    || self.pending_promotion.is_some()
                    || self.review().is_some()
                    || self.confirmation.is_some()
                {
                    self.notice = "Cannot claim a draw right now".into();
                } else {
                    match self.play.active_session_mut().game.claim_repetition() {
                        Ok(()) => {
                            self.play.local.clock.pause();
                            self.invalidate();
                            self.notice = "Draw claimed by threefold repetition".into();
                        }
                        Err(error) => self.notice = error,
                    }
                }
            }
            Message::ClockPreset(preset) => {
                if self.is_local() {
                    self.play.local.clock = Clock::new(preset);
                    self.notice = "Clock reset; press Start clock to play".into();
                }
            }
            Message::ClockToggle => {
                if self.is_local() {
                    let local = &mut self.play.local;
                    if local.clock.running_side().is_some() {
                        local.clock.pause();
                        self.notice = "Clock paused".into();
                    } else if !local.is_reviewing()
                        && !local.game.is_game_over()
                        && !self.busy
                        && local
                            .clock
                            .start(local.game.position.side_to_move(), Instant::now())
                    {
                        self.notice = "Clock running".into();
                    }
                }
            }
            Message::ClockTick => {}
            Message::CheckUpdates => {
                if !self.update_checking {
                    self.update_checking = true;
                    self.update_status = None;
                    return Task::perform(worker(updates::check), |result| {
                        Message::UpdateChecked(result.and_then(std::convert::identity))
                    });
                }
            }
            Message::UpdateChecked(result) => {
                self.update_checking = false;
                self.update_status = Some(result);
            }
            Message::OpenRelease => {
                if matches!(self.update_status, Some(Ok(UpdateStatus::Available(_)))) {
                    return Task::perform(worker(updates::open_release), |result| {
                        Message::BrowserOpened(result.and_then(std::convert::identity))
                    });
                }
            }
            Message::BrowserOpened(result) => {
                if let Err(error) = result {
                    self.update_status = Some(Err(error));
                }
            }
            Message::Review(ply) => {
                if self.review_ply(ply) && self.review().is_none() {
                    return self.maybe_search();
                }
            }
            Message::Flip => match self.workspace {
                Workspace::Analysis => self.analysis.flipped = !self.analysis.flipped,
                Workspace::Play => {
                    let session = self.play.active_session_mut();
                    session.flipped = !session.flipped;
                }
                _ => {}
            },
            Message::New => {
                if !self.is_board_workspace() {
                    return Task::none();
                }
                self.invalidate();
                match self.workspace {
                    Workspace::Analysis => {
                        self.analysis.game = Game::default();
                        self.analysis.review = None;
                        self.analysis.report = None;
                    }
                    _ => {
                        let session = self.play.active_session_mut();
                        session.game = Game::default();
                        session.review = None;
                        session.clock.reset();
                        session.last_archived_pgn = None;
                    }
                }
                self.notice = "New game".into();
                return self.maybe_search();
            }
            Message::Reset => {
                if !self.is_board_workspace() {
                    return Task::none();
                }
                self.invalidate();
                match self.workspace {
                    Workspace::Analysis => {
                        self.analysis.game.reset();
                        self.analysis.review = None;
                        self.analysis.report = None;
                    }
                    _ => {
                        let session = self.play.active_session_mut();
                        session.game.reset();
                        session.review = None;
                        session.clock.reset();
                        session.last_archived_pgn = None;
                    }
                }
                self.notice = "Position restarted".into();
                return self.maybe_search();
            }
            Message::Undo => {
                if !self.is_board_workspace() {
                    return Task::none();
                }
                if self.review().is_some() {
                    let target = self.current_ply().saturating_sub(1);
                    if self.review_ply(target) && self.review().is_none() {
                        return self.maybe_search();
                    }
                    return Task::none();
                }
                self.invalidate();
                let had_adjudication = self.game().has_adjudication();
                match self.workspace {
                    Workspace::Analysis => {
                        self.analysis.report = None;
                        self.analysis.game.undo();
                    }
                    _ => {
                        let engine_side = self
                            .is_stockfish()
                            .then(|| self.play.stockfish.player.side());
                        let session = self.play.active_session_mut();
                        session.clock.reset();
                        session.last_archived_pgn = None;
                        if session.game.undo()
                            && !had_adjudication
                            && engine_side
                                .is_some_and(|side| session.game.position.side_to_move() != side)
                        {
                            session.game.undo();
                        }
                    }
                }
                self.notice = "Move undone".into();
                return self.maybe_search();
            }
            Message::Analyze => {
                if !self.in_analysis() {
                    return Task::none();
                }
                // A single-position search replaces any running position search or
                // game review, but keeps a completed review for the same line.
                self.invalidate();
                return self.search();
            }
            Message::AnalyzeGame => return self.analyze_game(),
            Message::CancelAnalysis => {
                self.invalidate();
                self.notice = "Analysis cancelled".into();
            }
            Message::ReportTick => {}
            Message::ReportMove(index) => {
                if !self.in_analysis() {
                    return Task::none();
                }
                let Some(entry) = self
                    .analysis
                    .report
                    .as_ref()
                    .and_then(|report| report.moves.get(index))
                    .cloned()
                else {
                    return Task::none();
                };
                if index > self.total_plies() {
                    // Defensive: a review that does not fit the line on the board is stale.
                    self.analysis.report = None;
                    self.notice =
                        "Game review no longer matches the board; run Analyze entire game again"
                            .into();
                    return Task::none();
                }
                if !self.review_ply(index) {
                    return Task::none();
                }
                self.hint = Some(entry.before);
                self.notice = format!(
                    "{}: {}. Best move shown on the board.",
                    entry.label, entry.classification
                );
            }
            Message::Report(generation, result) => {
                if generation != self.generation || !self.in_analysis() {
                    return Task::none();
                }
                self.busy = false;
                self.search_cancel = None;
                self.report_progress = None;
                match result {
                    Ok(report) => {
                        self.notice = format!("Game review complete: {} moves", report.moves.len());
                        self.analysis.report = Some(report);
                    }
                    Err(error) => self.notice = error,
                }
            }
            Message::Engine(generation, result) => {
                if generation != self.generation {
                    return Task::none();
                }
                self.busy = false;
                self.search_cancel = None;
                match result {
                    Ok(analysis) => {
                        self.notice = format!(
                            "Evaluation (White): {} · depth {} · best {}",
                            analysis.score, analysis.depth, analysis.best_move
                        );
                        if self.is_stockfish()
                            && self.review().is_none()
                            && self.play.stockfish.game.position.side_to_move()
                                != self.play.stockfish.player.side()
                        {
                            self.hint = None;
                            let session = &mut self.play.stockfish;
                            if let Err(error) = session.game.play_uci(&analysis.best_move) {
                                self.notice = error;
                            } else if session.game.is_game_over() {
                                self.notice = format!("Game over: {}", session.game.result());
                            }
                        } else {
                            self.hint = Some(analysis);
                        }
                    }
                    Err(error) => self.notice = error,
                }
            }
            Message::Open => {
                return Task::perform(
                    worker(|| {
                        let Some(path) = rfd::FileDialog::new()
                            .add_filter("PGN", &["pgn"])
                            .pick_file()
                        else {
                            return Ok(None);
                        };
                        let data = std::fs::read(path).map_err(|e| e.to_string())?;
                        Game::from_pgn(&data).map(Box::new).map(Some)
                    }),
                    |result| Message::Opened(result.and_then(std::convert::identity)),
                );
            }
            Message::Opened(result) => match result {
                Ok(Some(game)) => {
                    if !self.is_board_workspace() {
                        return Task::none();
                    }
                    self.invalidate();
                    match self.workspace {
                        Workspace::Analysis => {
                            self.analysis.game = *game;
                            self.analysis.review = None;
                            self.analysis.report = None;
                        }
                        _ => {
                            let session = self.play.active_session_mut();
                            session.clock.reset();
                            session.game = *game;
                            session.review = None;
                            session.last_archived_pgn = None;
                        }
                    }
                    self.notice = "PGN loaded".into();
                    return self.maybe_search();
                }
                Ok(None) => {}
                Err(error) => self.notice = format!("Cannot open PGN: {error}"),
            },
            Message::Save => {
                let pgn = self.full_game().to_pgn();
                return Task::perform(
                    worker(move || {
                        let Some(path) = rfd::FileDialog::new()
                            .add_filter("PGN", &["pgn"])
                            .set_file_name("game.pgn")
                            .save_file()
                        else {
                            return Ok(false);
                        };
                        std::fs::write(path, pgn).map_err(|e| e.to_string())?;
                        Ok(true)
                    }),
                    |result| Message::Saved(result.and_then(std::convert::identity)),
                );
            }
            Message::Saved(result) => match result {
                Ok(true) => self.notice = "PGN saved".into(),
                Ok(false) => {}
                Err(error) => self.notice = format!("Cannot save PGN: {error}"),
            },
        }
        Task::none()
    }
    fn view(&self) -> Element<'_, Message> {
        responsive(move |size| self.layout(size)).into()
    }

    fn layout(&self, size: Size) -> Element<'_, Message> {
        let compact = size.width < 900.0 || size.height < 700.0;
        let board_size = if compact {
            (size.width - 48.0).min((size.height - 150.0).max(220.0))
        } else {
            (size.width - 430.0).min(size.height - 180.0)
        }
        .max(80.0);
        let is_analysis = self.workspace == Workspace::Analysis;
        let is_local = self.workspace == Workspace::Play && self.play.active == PlayKind::Local;
        let nav_button = |label: &'static str, workspace| {
            button(text(label).size(14))
                .on_press(Message::Navigate(workspace))
                .style(if self.workspace == workspace {
                    button::primary
                } else {
                    button::secondary
                })
                .padding([8, 11])
        };
        let brand: Element<'_, Message> = if compact {
            iced::widget::space().width(Length::Fill).into()
        } else {
            column![
                text("FERRUM").size(19),
                text("CHESS STUDIO").size(10).color(muted())
            ]
            .width(Length::Fill)
            .into()
        };
        let header = row![
            brand,
            nav_button("Play", Workspace::Play),
            nav_button("Analysis", Workspace::Analysis),
            nav_button("History", Workspace::History),
            nav_button("Settings", Workspace::Settings)
        ]
        .spacing(5)
        .align_y(iced::Alignment::Center);

        if self.workspace == Workspace::Settings {
            let check = button(if self.update_checking {
                "Checking…"
            } else {
                "Check for updates"
            })
            .style(button::secondary);
            let check = if self.update_checking {
                check
            } else {
                check.on_press(Message::CheckUpdates)
            };
            let mut updates = iced::widget::Column::new()
                .spacing(10)
                .push(text("Updates").size(20))
                .push(
                    text("A request to GitHub is made only when you press the button.")
                        .size(13)
                        .color(muted()),
                )
                .push(check);
            match &self.update_status {
                Some(Ok(UpdateStatus::Available(version))) => {
                    updates = updates
                        .push(text(format!("Version {version} is available.")))
                        .push(
                            button("Open release in browser")
                                .on_press(Message::OpenRelease)
                                .style(button::secondary),
                        );
                }
                Some(Ok(UpdateStatus::Current(version))) => {
                    updates = updates.push(text(format!("No newer release (latest: {version}).")))
                }
                Some(Err(error)) => updates = updates.push(text(error).size(13)),
                None => {}
            }
            let preview_size = (size.width - 120.0).clamp(160.0, 224.0);
            let preview = Canvas::new(AppearancePreview {
                preferences: &self.preferences,
            })
            .width(preview_size)
            .height(preview_size);
            let appearance = column![
                text("Appearance").size(20),
                text("Preview · starting position").size(12).color(muted()),
                preview,
                text("BOARD THEME").size(11).color(muted()),
                pick_list(
                    [BoardTheme::Forest, BoardTheme::Walnut, BoardTheme::Slate],
                    Some(self.preferences.board),
                    Message::BoardTheme
                )
                .width(Length::Fill),
                text("PIECE SET").size(11).color(muted()),
                pick_list(
                    [PieceSet::Livius, PieceSet::Meridian],
                    Some(self.preferences.pieces),
                    Message::PieceSet
                )
                .width(Length::Fill),
                checkbox(self.preferences.coordinates)
                    .label("Show board coordinates")
                    .on_toggle(Message::Coordinates),
                text(
                    self.settings_error
                        .as_deref()
                        .unwrap_or("Settings are stored on this device.")
                )
                .size(12)
                .color(muted()),
            ]
            .spacing(12);
            let appearance = container(appearance)
                .padding(20)
                .width(Length::Fill)
                .style(card_style);
            let updates = container(updates)
                .padding(20)
                .width(Length::Fill)
                .style(card_style);
            let cards: Element<'_, Message> = if compact {
                column![appearance, updates].spacing(16).into()
            } else {
                row![appearance, updates].spacing(16).into()
            };
            return container(
                column![
                    header,
                    text("Settings").size(28),
                    scrollable(cards).height(Length::Fill)
                ]
                .spacing(20)
                .padding(20),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        }
        if self.workspace == Workspace::History {
            let mut entries = iced::widget::Column::new()
                .spacing(8)
                .push(text("Saved sessions").size(19));
            if self.session_entries.is_empty() {
                entries = entries.push(
                    text("No saved unfinished games. Use Save progress on the game screen.")
                        .size(13)
                        .color(muted()),
                );
            } else {
                for (index, entry) in self.session_entries.iter().enumerate() {
                    let label = match entry.session.mode {
                        SessionMode::Local => "Local",
                        SessionMode::Stockfish => "Stockfish",
                    };
                    entries = entries.push(
                        button(
                            row![
                                column![
                                    text(format!(
                                        "{label}  ·  {} plies",
                                        entry.session.game.moves().len()
                                    ))
                                    .size(16),
                                    text(archive::display_date(entry.timestamp_ms))
                                        .size(12)
                                        .color(muted()),
                                ]
                                .spacing(4)
                                .width(Length::Fill),
                                text("Resume  →").size(13)
                            ]
                            .align_y(iced::Alignment::Center),
                        )
                        .on_press(Message::RequestResume(index))
                        .style(button::secondary)
                        .padding(14)
                        .width(Length::Fill),
                    );
                }
            }
            entries = entries.push(text("Completed games").size(19));
            if self.archive_entries.is_empty() {
                entries = entries.push(
                    text("No completed games saved yet.")
                        .size(13)
                        .color(muted()),
                );
            } else {
                for (i, entry) in self.archive_entries.iter().enumerate() {
                    entries = entries.push(
                        button(
                            row![
                                column![
                                    text(format!("Game {}  ·  {}", i + 1, entry.result)).size(17),
                                    text(format!(
                                        "{}  ·  {} plies  ·  {}",
                                        entry.mode,
                                        entry.plies,
                                        archive::display_date(entry.timestamp_ms)
                                    ))
                                    .size(12)
                                    .color(muted()),
                                ]
                                .spacing(4)
                                .width(Length::Fill),
                                text("Open in analysis  →").size(13)
                            ]
                            .align_y(iced::Alignment::Center),
                        )
                        .on_press(Message::OpenArchived(i))
                        .style(button::secondary)
                        .padding(14)
                        .width(Length::Fill),
                    );
                }
            }
            let confirm: Element<'_, Message> = if let Some(index) = self.pending_resume {
                let target = self
                    .session_entries
                    .get(index)
                    .map(|entry| match entry.session.mode {
                        SessionMode::Local => "Local",
                        SessionMode::Stockfish => "Stockfish",
                    })
                    .unwrap_or("saved");
                container(
                    column![
                        text(format!(
                            "Replace the current {target} game with this saved session?"
                        ))
                        .size(15),
                        text(
                            "The other game type and the Analysis board are kept. Clock times are not restored."
                        )
                        .size(12)
                        .color(muted()),
                        row![
                            button("Resume game").on_press(Message::ConfirmResume),
                            button("Cancel")
                                .on_press(Message::CancelResume)
                                .style(button::secondary)
                        ]
                        .spacing(8)
                    ]
                    .spacing(8),
                )
                .padding(12)
                .width(Length::Fill)
                .style(card_style)
                .into()
            } else {
                iced::widget::space().height(0).into()
            };
            return container(
                column![
                    header,
                    text("Game history").size(28),
                    text("Games are stored on this device.")
                        .size(14)
                        .color(muted()),
                    confirm,
                    text(
                        self.archive_error
                            .as_deref()
                            .or(self.history_warning.as_deref())
                            .or(self.session_warning.as_deref())
                            .unwrap_or("")
                    )
                    .size(13)
                    .color(Color::from_rgb8(235, 145, 140)),
                    scrollable(entries).height(Length::Fill)
                ]
                .spacing(12)
                .padding(20),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        }
        let board = Canvas::new(Board { app: self })
            .width(board_size)
            .height(board_size);
        let board: Element<'_, Message> = if self.pending_promotion.is_some() {
            let side = self.game().position.side_to_move();
            let choice = |label, kind: Promotion| {
                button(
                    column![
                        svg::Svg::new(
                            piece_handle(self.preferences.pieces, side, kind.role()).clone()
                        )
                        .width(42)
                        .height(42),
                        text(label).size(12),
                    ]
                    .align_x(iced::Alignment::Center)
                    .spacing(3),
                )
                .style(button::secondary)
                .padding(6)
                .on_press(Message::Promote(kind))
            };
            let dialog = container(
                column![
                    text("CHOOSE PROMOTION").size(13).color(accent()),
                    row![
                        choice("Queen", Promotion::Queen),
                        choice("Rook", Promotion::Rook),
                        choice("Bishop", Promotion::Bishop),
                        choice("Knight", Promotion::Knight)
                    ]
                    .spacing(4),
                    button("Cancel")
                        .on_press(Message::CancelPromotion)
                        .style(button::text),
                ]
                .spacing(10),
            )
            .padding(16)
            .style(card_style);
            iced::widget::stack![
                board,
                container(dialog).center_x(board_size).center_y(board_size)
            ]
            .into()
        } else {
            board.into()
        };
        let top_side = if self.flipped() {
            Side::White
        } else {
            Side::Black
        };
        let bottom_side = !top_side;
        let side_label = |side: Side| -> &'static str {
            if is_analysis {
                "Analysis"
            } else if is_local {
                "Local player"
            } else if self.play.stockfish.player.side() == side {
                "You"
            } else {
                "Stockfish"
            }
        };
        let player_row = |side: Side| {
            row![
                text(format!("{side:?}")).size(16),
                text("  •  ").color(muted()),
                text(side_label(side)).size(13).color(muted()),
                iced::widget::space().width(Length::Fill),
                text(if is_local && self.play.local.clock.enabled() {
                    self.play.local.clock.formatted(side)
                } else {
                    String::new()
                })
                .size(18),
            ]
            .width(Length::Fill)
            .align_y(iced::Alignment::Center)
        };
        let board_area = column![player_row(top_side), board, player_row(bottom_side)]
            .spacing(8)
            .width(board_size);

        let current_ply = self.current_ply();
        let moves = self.full_game().numbered_moves();
        let total_moves = moves.len();
        let status = if self.busy {
            "ENGINE THINKING"
        } else if self.review().is_some() {
            "REVIEW"
        } else if self.game().is_game_over() {
            "GAME OVER"
        } else {
            "READY"
        };
        let heading = if is_analysis {
            "Analysis board"
        } else if is_local {
            "Local game"
        } else {
            "Play Stockfish"
        };
        let tab = |label: &'static str, value| {
            button(text(label).size(13))
                .on_press(Message::Panel(value))
                .style(if self.panel_tab == value {
                    button::primary
                } else {
                    button::secondary
                })
                .padding([7, 9])
        };
        let tabs = row![
            tab("Moves", PanelTab::Moves),
            tab(
                if is_analysis { "Review" } else { "Game" },
                PanelTab::Actions
            ),
            tab("Position", PanelTab::Position)
        ]
        .spacing(5);
        let status_card = container(
            column![
                text(status).size(11).color(accent()),
                text(&self.notice).size(13)
            ]
            .spacing(5),
        )
        .padding(10)
        .width(Length::Fill)
        .style(card_style);
        let body: Element<'_, Message> = match self.panel_tab {
            PanelTab::Moves => {
                let move_list: Element<'_, Message> = if moves.is_empty() {
                    text("Moves will appear here.")
                        .size(13)
                        .color(muted())
                        .into()
                } else {
                    column(moves.into_iter().enumerate().map(|(i, label)| {
                        button(text(label).size(14).width(Length::Fill))
                            .style(if current_ply == i + 1 {
                                button::secondary
                            } else {
                                button::text
                            })
                            .padding([4, 8])
                            .width(Length::Fill)
                            .on_press(Message::Review(i + 1))
                            .into()
                    }))
                    .spacing(2)
                    .into()
                };
                let move_height = if compact {
                    Length::Fixed(150.0)
                } else {
                    Length::Fill
                };
                let actions: Element<'_, Message> = if is_analysis {
                    button("Analyze position")
                        .on_press(Message::Analyze)
                        .style(button::secondary)
                        .into()
                } else if self.confirmation == Some(Confirmation::ReplaceAnalysis) {
                    column![
                        text("Replace the Analysis board with this game?").size(12),
                        row![
                            button("Replace").on_press(Message::ConfirmResult),
                            button("Cancel")
                                .on_press(Message::CancelResult)
                                .style(button::secondary)
                        ]
                        .spacing(6)
                    ]
                    .spacing(6)
                    .into()
                } else {
                    row![
                        button("Copy game to Analysis")
                            .on_press(Message::CopyToAnalysis)
                            .style(button::secondary),
                        button("Save progress")
                            .on_press(Message::SaveSession)
                            .style(button::secondary)
                    ]
                    .spacing(6)
                    .into()
                };
                column![
                    row![
                        button("New").on_press(Message::New),
                        button("Undo")
                            .on_press(Message::Undo)
                            .style(button::secondary),
                        button("Flip")
                            .on_press(Message::Flip)
                            .style(button::secondary)
                    ]
                    .spacing(6),
                    row![
                        button("|<")
                            .on_press(Message::Review(0))
                            .style(button::secondary),
                        button("<")
                            .on_press(Message::Review(current_ply.saturating_sub(1)))
                            .style(button::secondary),
                        button(">")
                            .on_press(Message::Review((current_ply + 1).min(total_moves)))
                            .style(button::secondary),
                        button(">|")
                            .on_press(Message::Review(total_moves))
                            .style(button::secondary),
                        text(format!("{current_ply} / {total_moves}"))
                            .size(12)
                            .color(muted())
                    ]
                    .spacing(6)
                    .align_y(iced::Alignment::Center),
                    container(scrollable(move_list).height(move_height))
                        .padding(8)
                        .width(Length::Fill)
                        .height(move_height)
                        .style(card_style),
                    actions,
                ]
                .spacing(10)
                .height(if compact {
                    Length::Shrink
                } else {
                    Length::Fill
                })
                .into()
            }
            PanelTab::Actions if is_analysis => {
                let review_control: Element<'_, Message> =
                    if let Some(progress) = &self.report_progress {
                        column![
                            text(format!(
                                "Reviewing positions: {} / {}",
                                progress.load(Ordering::Relaxed),
                                total_moves + 1
                            ))
                            .size(12),
                            button("Cancel game review")
                                .on_press(Message::CancelAnalysis)
                                .style(button::secondary)
                        ]
                        .spacing(6)
                        .into()
                    } else {
                        button("Analyze entire game")
                            .on_press(Message::AnalyzeGame)
                            .style(button::secondary)
                            .into()
                    };
                let details: Element<'_, Message> = if let Some(report) = &self.analysis.report {
                    let entries = report.moves.iter().enumerate().map(|(index, review)| {
                        let loss = review
                            .centipawn_loss
                            .map(|v| format!(" · {v} cp"))
                            .unwrap_or_default();
                        button(
                            text(format!(
                                "{}  ·  {}{}",
                                review.label, review.classification, loss
                            ))
                            .size(13)
                            .width(Length::Fill),
                        )
                        .on_press(Message::ReportMove(index))
                        .style(button::text)
                        .width(Length::Fill)
                        .into()
                    });
                    scrollable(column(entries).spacing(2))
                        .height(if compact {
                            Length::Fixed(160.0)
                        } else {
                            Length::Fill
                        })
                        .into()
                } else {
                    text("Select Analyze entire game to review the main line.")
                        .size(13)
                        .color(muted())
                        .into()
                };
                column![
                    text("ENGINE DEPTH").size(11).color(muted()),
                    pick_list(DEPTH_OPTIONS, Some(self.analysis.depth), Message::Depth)
                        .width(Length::Fill),
                    review_control,
                    text("Approximate evaluation; select a move to inspect.")
                        .size(12)
                        .color(muted()),
                    details
                ]
                .spacing(10)
                .height(if compact {
                    Length::Shrink
                } else {
                    Length::Fill
                })
                .into()
            }
            PanelTab::Actions => {
                let kind = self.play.active;
                let session = self.play.session(kind);
                let result_controls: Element<'_, Message> =
                    if let Some(confirmation) = self.confirmation {
                        let (label, confirm): (String, &'static str) = match confirmation {
                            Confirmation::Resign(side) => {
                                (format!("Confirm {side:?} resigns?"), "Confirm")
                            }
                            Confirmation::AgreeDraw => {
                                ("Confirm both players agree to a draw?".into(), "Confirm")
                            }
                            Confirmation::ReplaceAnalysis => (
                                "Replace the Analysis board with this game?".into(),
                                "Replace",
                            ),
                        };
                        column![
                            text(label).size(13),
                            row![
                                button(confirm).on_press(Message::ConfirmResult),
                                button("Cancel")
                                    .on_press(Message::CancelResult)
                                    .style(button::secondary)
                            ]
                            .spacing(6)
                        ]
                        .spacing(6)
                        .into()
                    } else if session.is_reviewing() {
                        text("Return to the latest move to play.")
                            .size(12)
                            .color(muted())
                            .into()
                    } else {
                        let game = &session.game;
                        let mut controls = iced::widget::Column::new().spacing(6);
                        if !game.is_game_over() {
                            controls = controls.push(
                                button("Resign")
                                    .on_press(Message::RequestResign)
                                    .style(button::secondary),
                            );
                        }
                        if is_local && !game.is_game_over() {
                            controls = controls.push(
                                button("Agree draw")
                                    .on_press(Message::RequestDraw)
                                    .style(button::secondary),
                            );
                        }
                        if game.can_claim_repetition() {
                            controls = controls.push(
                                button("Claim threefold draw")
                                    .on_press(Message::ClaimRepetition)
                                    .style(button::secondary),
                            );
                        }
                        controls.into()
                    };
                let clock: Element<'_, Message> = if is_local {
                    let local = &self.play.local;
                    column![
                        text("LOCAL CLOCK").size(11).color(muted()),
                        row![
                            pick_list(
                                [
                                    ClockPreset::Off,
                                    ClockPreset::ThreePlusTwo,
                                    ClockPreset::FivePlusThree,
                                    ClockPreset::Ten,
                                    ClockPreset::FifteenPlusTen
                                ],
                                Some(local.clock.preset()),
                                Message::ClockPreset
                            )
                            .width(Length::Fill),
                            button(if local.clock.running_side().is_some() {
                                "Pause"
                            } else {
                                "Start"
                            })
                            .on_press(Message::ClockToggle)
                            .style(button::secondary)
                        ]
                        .spacing(6),
                        text("Switching game type pauses the clock. Changing the preset or undoing resets both clocks.")
                            .size(11)
                            .color(muted())
                    ]
                    .spacing(6)
                    .into()
                } else {
                    let stockfish = &self.play.stockfish;
                    let mut section = iced::widget::Column::new().spacing(6);
                    section = section.push(text("PLAY AS").size(11).color(muted()));
                    if stockfish.is_unstarted() {
                        section = section.push(
                            pick_list(
                                [Player::White, Player::Black],
                                Some(stockfish.player),
                                Message::Player,
                            )
                            .width(Length::Fill),
                        );
                    } else {
                        section = section.push(
                            text(format!(
                                "You play {} · press New to change sides",
                                stockfish.player
                            ))
                            .size(12),
                        );
                    }
                    section = section
                        .push(text("ENGINE DEPTH").size(11).color(muted()))
                        .push(
                            pick_list(DEPTH_OPTIONS, Some(stockfish.depth), Message::Depth)
                                .width(Length::Fill),
                        );
                    section.into()
                };
                column![
                    text("GAME TYPE").size(11).color(muted()),
                    pick_list(
                        [PlayKind::Stockfish, PlayKind::Local],
                        Some(kind),
                        Message::PlayKind
                    )
                    .width(Length::Fill),
                    clock,
                    result_controls
                ]
                .spacing(10)
                .into()
            }
            PanelTab::Position => column![
                text("ENTER A MOVE").size(11).color(muted()),
                row![
                    text_input("e2e4", &self.move_input)
                        .on_input(Message::MoveTextChanged)
                        .on_submit(Message::SubmitMove)
                        .width(Length::Fill),
                    button("Move")
                        .on_press(Message::SubmitMove)
                        .style(button::secondary)
                ]
                .spacing(6),
                text("POSITION FEN").size(11).color(muted()),
                text_input("Paste FEN", &self.fen_input)
                    .on_input(Message::FenChanged)
                    .on_submit(Message::LoadFen),
                row![
                    button("Load FEN")
                        .on_press(Message::LoadFen)
                        .style(button::secondary),
                    button("Copy FEN")
                        .on_press(Message::CopyFen)
                        .style(button::secondary)
                ]
                .spacing(6),
                row![
                    button("Open PGN")
                        .on_press(Message::Open)
                        .style(button::secondary),
                    button("Save PGN")
                        .on_press(Message::Save)
                        .style(button::secondary)
                ]
                .spacing(6),
                button("Restart position")
                    .on_press(Message::Reset)
                    .style(button::text),
            ]
            .spacing(10)
            .into(),
        };
        let panel = column![
            text(heading).size(23),
            status_card,
            text(self.archive_error.as_deref().unwrap_or(""))
                .size(12)
                .color(Color::from_rgb8(235, 145, 140)),
            tabs,
            body
        ]
        .spacing(10)
        .width(Length::Fill)
        .height(if compact {
            Length::Shrink
        } else {
            Length::Fill
        });
        let content: Element<'_, Message> = if compact {
            scrollable(column![container(board_area).center_x(Length::Fill), panel].spacing(18))
                .height(Length::Fill)
                .into()
        } else {
            row![
                container(board_area)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .width(Length::Fill)
                    .height(Length::Fill),
                container(panel).width(340).height(Length::Fill)
            ]
            .spacing(20)
            .height(Length::Fill)
            .into()
        };
        container(column![header, content].spacing(16).padding(20))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(cancel) = self.search_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}
fn muted() -> Color {
    Color::from_rgb8(149, 160, 154)
}

fn board_color(theme: BoardTheme, light: bool) -> Color {
    match (theme, light) {
        (BoardTheme::Forest, true) => Color::from_rgb8(232, 231, 210),
        (BoardTheme::Forest, false) => Color::from_rgb8(113, 145, 119),
        (BoardTheme::Walnut, true) => Color::from_rgb8(237, 218, 187),
        (BoardTheme::Walnut, false) => Color::from_rgb8(151, 104, 75),
        (BoardTheme::Slate, true) => Color::from_rgb8(218, 226, 226),
        (BoardTheme::Slate, false) => Color::from_rgb8(103, 125, 137),
    }
}

fn accent() -> Color {
    Color::from_rgb8(160, 195, 137)
}

fn card_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Color::from_rgb8(33, 41, 40).into()),
        border: iced::border::rounded(8),
        ..container::Style::default()
    }
}

// Handles are reused between frames so the renderer can cache the SVG data.
fn piece_handle(set: PieceSet, color: Side, piece: Role) -> &'static svg::Handle {
    static PIECES: OnceLock<[svg::Handle; 24]> = OnceLock::new();
    let pieces = PIECES.get_or_init(|| {
        [
            include_bytes!("../assets/pieces/livius/wk.svg").as_slice(),
            include_bytes!("../assets/pieces/livius/wq.svg").as_slice(),
            include_bytes!("../assets/pieces/livius/wr.svg").as_slice(),
            include_bytes!("../assets/pieces/livius/wb.svg").as_slice(),
            include_bytes!("../assets/pieces/livius/wn.svg").as_slice(),
            include_bytes!("../assets/pieces/livius/wp.svg").as_slice(),
            include_bytes!("../assets/pieces/livius/bk.svg").as_slice(),
            include_bytes!("../assets/pieces/livius/bq.svg").as_slice(),
            include_bytes!("../assets/pieces/livius/br.svg").as_slice(),
            include_bytes!("../assets/pieces/livius/bb.svg").as_slice(),
            include_bytes!("../assets/pieces/livius/bn.svg").as_slice(),
            include_bytes!("../assets/pieces/livius/bp.svg").as_slice(),
            include_bytes!("../assets/pieces/meridian/wk.svg").as_slice(),
            include_bytes!("../assets/pieces/meridian/wq.svg").as_slice(),
            include_bytes!("../assets/pieces/meridian/wr.svg").as_slice(),
            include_bytes!("../assets/pieces/meridian/wb.svg").as_slice(),
            include_bytes!("../assets/pieces/meridian/wn.svg").as_slice(),
            include_bytes!("../assets/pieces/meridian/wp.svg").as_slice(),
            include_bytes!("../assets/pieces/meridian/bk.svg").as_slice(),
            include_bytes!("../assets/pieces/meridian/bq.svg").as_slice(),
            include_bytes!("../assets/pieces/meridian/br.svg").as_slice(),
            include_bytes!("../assets/pieces/meridian/bb.svg").as_slice(),
            include_bytes!("../assets/pieces/meridian/bn.svg").as_slice(),
            include_bytes!("../assets/pieces/meridian/bp.svg").as_slice(),
        ]
        .map(svg::Handle::from_memory)
    });
    let offset = if color == Side::White { 0 } else { 6 };
    let index = match piece {
        Role::King => 0,
        Role::Queen => 1,
        Role::Rook => 2,
        Role::Bishop => 3,
        Role::Knight => 4,
        Role::Pawn => 5,
    };
    let set_offset = if set == PieceSet::Livius { 0 } else { 12 };
    &pieces[set_offset + offset + index]
}

// Return the shaft endpoint and the two corners of a scalable arrowhead.
fn arrow_head(from: Point, to: Point, cell: f32) -> Option<(Point, Point, Point)> {
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    let length = (dx * dx + dy * dy).sqrt();
    if length <= f32::EPSILON {
        return None;
    }
    let (x, y) = (dx / length, dy / length);
    let tip = Point::new(to.x - x * cell * 0.28, to.y - y * cell * 0.28);
    let half = cell * 0.18;
    Some((
        tip,
        Point::new(tip.x - y * half, tip.y + x * half),
        Point::new(tip.x + y * half, tip.y - x * half),
    ))
}

/// A non-interactive starting position, independent of the current game.
struct AppearancePreview<'a> {
    preferences: &'a Preferences,
}
fn preview_square(x: usize, y: usize) -> Option<Square> {
    if x >= 8 || y >= 8 {
        return None;
    }
    Square::try_index((7 - y) * 8 + x)
}
impl canvas::Program<Message> for AppearancePreview<'_> {
    type State = ();
    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let cell = bounds.width.min(bounds.height) / 8.0;
        let board = cozy_chess::Board::default();
        for y in 0..8 {
            for x in 0..8 {
                let Some(square) = preview_square(x, y) else {
                    continue;
                };
                let top_left = Point::new(x as f32 * cell, y as f32 * cell);
                let light = (x + y) % 2 == 0;
                frame.fill_rectangle(
                    top_left,
                    Size::new(cell, cell),
                    board_color(self.preferences.board, light),
                );
                if let (Some(color), Some(piece)) = (board.color_on(square), board.piece_on(square))
                {
                    frame.draw_svg(
                        Rectangle {
                            x: top_left.x + cell * 0.025,
                            y: top_left.y + cell * 0.025,
                            width: cell * 0.95,
                            height: cell * 0.95,
                        },
                        piece_handle(self.preferences.pieces, color, piece),
                    );
                }
                if self.preferences.coordinates {
                    let name = square.to_string();
                    let color = if light {
                        Color::from_rgb8(99, 127, 101)
                    } else {
                        Color::from_rgb8(226, 230, 208)
                    };
                    if x == 0 {
                        frame.fill_text(canvas::Text {
                            content: name[1..2].into(),
                            position: Point::new(
                                top_left.x + cell * 0.06,
                                top_left.y + cell * 0.04,
                            ),
                            size: (cell * 0.17).into(),
                            color,
                            ..canvas::Text::default()
                        });
                    }
                    if y == 7 {
                        frame.fill_text(canvas::Text {
                            content: name[..1].into(),
                            position: Point::new(
                                top_left.x + cell * 0.82,
                                top_left.y + cell * 0.79,
                            ),
                            size: (cell * 0.17).into(),
                            color,
                            ..canvas::Text::default()
                        });
                    }
                }
            }
        }
        vec![frame.into_geometry()]
    }
}

#[derive(Default)]
struct BoardState {
    pressed: Option<(Square, Point)>,
    dragging: bool,
}

struct Board<'a> {
    app: &'a App,
}
impl Board<'_> {
    fn square(&self, point: Point, size: f32) -> Option<Square> {
        if size <= 0.0 || !(0.0..size).contains(&point.x) || !(0.0..size).contains(&point.y) {
            return None;
        }
        let cell = size / 8.0;
        let x = (point.x / cell) as u8;
        let y = (point.y / cell) as u8;
        let (file, rank) = if self.app.flipped() {
            (7 - x, y)
        } else {
            (x, 7 - y)
        };
        Square::try_index(usize::from(rank) * 8 + usize::from(file))
    }
    fn center(&self, sq: Square, size: f32) -> Point {
        let name = sq.to_string();
        let b = name.as_bytes();
        let (f, r) = (b[0] - b'a', b[1] - b'1');
        let (x, y) = if self.app.flipped() {
            (7 - f, r)
        } else {
            (f, 7 - r)
        };
        let cell = size / 8.0;
        Point::new((f32::from(x) + 0.5) * cell, (f32::from(y) + 0.5) * cell)
    }
}
impl canvas::Program<Message> for Board<'_> {
    type State = BoardState;
    fn update(
        &self,
        state: &mut Self::State,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        let size = bounds.width.min(bounds.height);
        match event {
            canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let position = cursor.position_in(bounds)?;
                let sq = self.square(position, size)?;
                state.pressed = Some((sq, position));
                state.dragging = false;
                Some(canvas::Action::publish(Message::Click(sq)).and_capture())
            }
            canvas::Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                if let (Some((_, origin)), Some(position)) =
                    (state.pressed, cursor.position_from(bounds.position()))
                {
                    let dx = position.x - origin.x;
                    let dy = position.y - origin.y;
                    if dx * dx + dy * dy > 25.0 {
                        state.dragging = true;
                    }
                    return Some(canvas::Action::request_redraw());
                }
                None
            }
            canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                let (from, _) = state.pressed.take()?;
                state.dragging = false;
                if let Some(to) = cursor
                    .position_in(bounds)
                    .and_then(|p| self.square(p, size))
                {
                    if from != to {
                        return Some(
                            canvas::Action::publish(Message::Drag(from, to)).and_capture(),
                        );
                    }
                }
                Some(canvas::Action::request_redraw())
            }
            canvas::Event::Mouse(mouse::Event::CursorLeft) => {
                state.pressed = None;
                state.dragging = false;
                Some(canvas::Action::request_redraw())
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        // Separate overlay keeps hints and capture targets above SVG pieces.
        let mut overlay = Frame::new(renderer, bounds.size());
        let size = bounds.width.min(bounds.height);
        let cell = size / 8.0;
        let dragged = state.pressed.and_then(|(square, _)| {
            (state.dragging
                && self.app.selected == Some(square)
                && !self.app.busy
                && self.app.pending_promotion.is_none())
            .then(|| cursor.position_from(bounds.position()).map(|p| (square, p)))
            .flatten()
        });
        let targets = self
            .app
            .selected
            .map(|s| self.app.game().legal_targets(s))
            .unwrap_or_default();
        let last = self.app.game().last_move();
        for y in 0..8 {
            for x in 0..8 {
                let top_left = Point::new(x as f32 * cell, y as f32 * cell);
                let Some(square) = self.square(
                    Point::new(top_left.x + cell / 2.0, top_left.y + cell / 2.0),
                    size,
                ) else {
                    continue;
                };
                let is_last = matches!(last, Some((from, to)) if square == from || square == to);
                let light = (x + y) % 2 == 0;
                let in_check = self
                    .app
                    .game()
                    .position
                    .king(self.app.game().position.side_to_move())
                    == square
                    && !self.app.game().position.checkers().is_empty();
                let color = if in_check {
                    Color::from_rgb8(198, 105, 91)
                } else if self.app.selected == Some(square) {
                    Color::from_rgb8(225, 198, 108)
                } else if is_last {
                    if light {
                        Color::from_rgb8(211, 214, 139)
                    } else {
                        Color::from_rgb8(163, 179, 105)
                    }
                } else {
                    board_color(self.app.preferences.board, light)
                };
                frame.fill_rectangle(top_left, Size::new(cell, cell), color);
                if targets.contains(&square) {
                    let center = Point::new(top_left.x + cell / 2.0, top_left.y + cell / 2.0);
                    if self.app.game().position.piece_on(square).is_some() {
                        overlay.stroke(
                            &Path::circle(center, cell * 0.44),
                            Stroke::default()
                                .with_width(cell * 0.08)
                                .with_color(Color::from_rgba8(24, 46, 35, 0.55)),
                        );
                    } else {
                        frame.fill(
                            &Path::circle(center, cell * 0.14),
                            Color::from_rgba8(24, 46, 35, 0.35),
                        );
                    }
                }
                if dragged.is_none_or(|(dragged_square, _)| dragged_square != square) {
                    if let (Some(color), Some(piece)) = (
                        self.app.game().position.color_on(square),
                        self.app.game().position.piece_on(square),
                    ) {
                        frame.draw_svg(
                            Rectangle {
                                x: top_left.x + cell * 0.025,
                                y: top_left.y + cell * 0.025,
                                width: cell * 0.95,
                                height: cell * 0.95,
                            },
                            piece_handle(self.app.preferences.pieces, color, piece),
                        );
                    }
                }
                let name = square.to_string();
                let label_color = if light {
                    Color::from_rgb8(99, 127, 101)
                } else {
                    Color::from_rgb8(226, 230, 208)
                };
                if self.app.preferences.coordinates && x == 0 {
                    frame.fill_text(canvas::Text {
                        content: name[1..2].into(),
                        position: Point::new(top_left.x + cell * 0.06, top_left.y + cell * 0.04),
                        size: (cell * 0.17).into(),
                        color: label_color,
                        ..canvas::Text::default()
                    });
                }
                if self.app.preferences.coordinates && y == 7 {
                    frame.fill_text(canvas::Text {
                        content: name[..1].into(),
                        position: Point::new(top_left.x + cell * 0.82, top_left.y + cell * 0.79),
                        size: (cell * 0.17).into(),
                        color: label_color,
                        ..canvas::Text::default()
                    });
                }
            }
        }
        if let Some((square, position)) = dragged {
            if let (Some(color), Some(piece)) = (
                self.app.game().position.color_on(square),
                self.app.game().position.piece_on(square),
            ) {
                frame.draw_svg(
                    Rectangle {
                        x: position.x - cell * 0.475,
                        y: position.y - cell * 0.475,
                        width: cell * 0.95,
                        height: cell * 0.95,
                    },
                    piece_handle(self.app.preferences.pieces, color, piece),
                );
            }
        }
        let hint = self.app.hint.as_ref().and_then(|analysis| {
            Some((
                analysis.best_move.get(..2)?.parse().ok()?,
                analysis.best_move.get(2..4)?.parse().ok()?,
            ))
        });
        if let Some((from, to)) = hint {
            let a = self.center(from, size);
            let b = self.center(to, size);
            if let Some((tip, left, right)) = arrow_head(a, b, cell) {
                let orange = Color::from_rgba8(242, 153, 45, 0.85);
                overlay.stroke(
                    &Path::line(a, tip),
                    Stroke::default().with_width(cell * 0.11).with_color(orange),
                );
                overlay.fill(
                    &Path::new(|builder| {
                        builder.move_to(b);
                        builder.line_to(left);
                        builder.line_to(right);
                        builder.close();
                    }),
                    orange,
                );
            }
        }
        vec![frame.into_geometry(), overlay.into_geometry()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "ferrum-ui-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn sample_review(label: &str, best_move: &str) -> report::MoveReview {
        report::MoveReview {
            label: label.into(),
            before: Analysis {
                best_move: best_move.into(),
                score: "25 cp".into(),
                depth: 4,
            },
            classification: "Good",
            centipawn_loss: Some(12),
        }
    }

    fn sample_report() -> GameReport {
        GameReport {
            moves: vec![sample_review("1. e4", "d2d4")],
        }
    }

    #[test]
    fn board_coordinates_follow_player_orientation() {
        let mut app = App::default();
        let board = Board { app: &app };
        assert_eq!(board.square(Point::new(0.0, 0.0), 512.0), Some(Square::A8));
        assert_eq!(
            board.square(Point::new(511.0, 511.0), 512.0),
            Some(Square::H1)
        );
        assert_eq!(board.square(Point::new(512.0, 0.0), 512.0), None);
        assert_eq!(board.square(Point::new(-1.0, 0.0), 512.0), None);
        for size in [80.0, 300.0, 512.0, 900.0] {
            for square in [Square::A1, Square::E4, Square::H8] {
                assert_eq!(board.square(board.center(square, size), size), Some(square));
            }
        }
        app.play.stockfish.flipped = true;
        let board = Board { app: &app };
        assert_eq!(board.square(Point::new(0.0, 0.0), 512.0), Some(Square::H1));
        assert_eq!(
            board.square(Point::new(511.0, 511.0), 512.0),
            Some(Square::A8)
        );
        for size in [80.0, 300.0, 512.0, 900.0] {
            for square in [Square::A1, Square::E4, Square::H8] {
                assert_eq!(board.square(board.center(square, size), size), Some(square));
            }
        }
    }

    #[test]
    fn hint_arrow_is_scalable_and_handles_zero_length() {
        let from = Point::new(0.0, 0.0);
        let to = Point::new(100.0, 0.0);
        let (tip, left, right) = arrow_head(from, to, 50.0).unwrap();
        assert!((tip.x - 86.0).abs() < 0.01);
        assert!(left.y > 0.0 && right.y < 0.0);
        assert!(arrow_head(from, from, 50.0).is_none());
    }

    #[test]
    fn flipping_preserves_game_and_player() {
        let mut app = App::default();
        app.play.stockfish.game.play_uci("e2e4").unwrap();
        let fen = app.play.stockfish.game.fen();
        let _ = app.update(Message::Flip);
        assert!(app.flipped());
        assert!(app.play.stockfish.flipped);
        assert_eq!(app.play.stockfish.player, Player::White);
        assert_eq!(app.game().fen(), fen);
        // Flipping the Play board does not touch the other sessions.
        assert!(!app.play.local.flipped);
        assert!(!app.analysis.flipped);
        let _ = app.update(Message::Flip);
        assert!(!app.flipped());
    }

    #[test]
    fn appearance_preview_uses_initial_position_and_current_preferences() {
        let mut app = App::default();
        app.play.stockfish.game.play_uci("e2e4").unwrap();
        let before = app.play.stockfish.game.fen();
        app.preferences.board = BoardTheme::Walnut;
        app.preferences.pieces = PieceSet::Meridian;
        app.preferences.coordinates = false;
        let preview = AppearancePreview {
            preferences: &app.preferences,
        };
        assert_eq!(preview.preferences.board, BoardTheme::Walnut);
        assert_eq!(preview.preferences.pieces, PieceSet::Meridian);
        assert!(!preview.preferences.coordinates);
        assert_eq!(preview_square(0, 0), Some(Square::A8));
        assert_eq!(preview_square(7, 7), Some(Square::H1));
        assert_eq!(preview_square(8, 0), None);
        assert_eq!(
            cozy_chess::Board::default().piece_on(Square::E2),
            Some(Role::Pawn)
        );
        assert_eq!(app.game().fen(), before);
    }

    #[test]
    fn saved_session_requires_confirmation_and_restores_game_settings() {
        let mut app = App::default();
        let dir = temp_dir("session");
        app.session_dir = Some(dir.clone());
        app.play.active = PlayKind::Local;
        app.play.local.game.play_uci("e2e4").unwrap();
        app.play.local.depth = 6;
        app.play.local.flipped = true;
        let saved_fen = app.play.local.game.fen();
        let _ = app.update(Message::SaveSession);
        app.play.local.game.play_uci("e7e5").unwrap();
        let current_fen = app.play.local.game.fen();
        let _ = app.update(Message::Navigate(Workspace::History));
        assert_eq!(app.session_entries.len(), 1);
        let _ = app.update(Message::RequestResume(0));
        let _ = app.update(Message::CancelResume);
        assert_eq!(app.play.local.game.fen(), current_fen);
        let _ = app.update(Message::RequestResume(0));
        let _ = app.update(Message::ConfirmResume);
        assert_eq!(app.workspace, Workspace::Play);
        assert_eq!(app.play.active, PlayKind::Local);
        assert_eq!(app.play.local.game.fen(), saved_fen);
        assert_eq!(app.play.local.depth, 6);
        assert!(app.play.local.flipped);
        assert!(!app.play.local.clock.enabled());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn all_piece_images_are_distinct() {
        let mut ids = Vec::new();
        for color in [Side::White, Side::Black] {
            for piece in [
                Role::King,
                Role::Queen,
                Role::Rook,
                Role::Bishop,
                Role::Knight,
                Role::Pawn,
            ] {
                ids.push(piece_handle(PieceSet::Livius, color, piece).id());
                ids.push(piece_handle(PieceSet::Meridian, color, piece).id());
            }
        }
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 24);
    }

    #[test]
    fn promotion_waits_for_choice_and_supports_underpromotion() {
        let mut app = App::default();
        app.play.stockfish.game =
            Game::from_pgn(b"[FEN \"7k/P7/5K2/8/8/8/8/8 w - - 0 1\"]\n\n*").unwrap();
        let before = app.play.stockfish.game.fen();
        let _ = app.update(Message::Drag(Square::A7, Square::A8));
        assert_eq!(app.pending_promotion, Some((Square::A7, Square::A8)));
        assert_eq!(app.game().fen(), before);
        let _ = app.update(Message::Click(Square::F6));
        assert_eq!(app.game().fen(), before);
        let _ = app.update(Message::CancelPromotion);
        assert_eq!(app.pending_promotion, None);
        assert_eq!(app.selected, None);
        let _ = app.update(Message::Drag(Square::A7, Square::A8));
        let _ = app.update(Message::Promote(Promotion::Knight));
        assert_eq!(app.game().position.piece_on(Square::A8), Some(Role::Knight));
        assert_eq!(app.pending_promotion, None);
    }

    #[test]
    fn text_move_validates_and_plays() {
        let mut app = App::default();
        let _ = app.update(Message::MoveTextChanged("bad".into()));
        let _ = app.update(Message::SubmitMove);
        assert_eq!(app.game().fen(), Game::default().fen());
        assert!(app.notice.contains("Enter a move"));
        let _ = app.update(Message::MoveTextChanged("e2e4".into()));
        let _ = app.update(Message::SubmitMove);
        assert_eq!(app.game().moves(), ["e4"]);
        assert!(app.move_input.is_empty());
        assert!(app.busy);
    }

    #[test]
    fn canvas_drag_emits_click_and_drag_at_scaled_coordinates() {
        use iced::widget::canvas::Program;
        let app = App::default();
        let board = Board { app: &app };
        let mut state = BoardState::default();
        let bounds = Rectangle {
            x: 10.0,
            y: 20.0,
            width: 400.0,
            height: 400.0,
        };
        let from = board.center(Square::E2, 400.0);
        let to = board.center(Square::E4, 400.0);
        let cursor =
            |p: Point| mouse::Cursor::Available(Point::new(p.x + bounds.x, p.y + bounds.y));
        let press = canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let action = board
            .update(&mut state, &press, bounds, cursor(from))
            .unwrap();
        assert!(matches!(
            action.into_inner().0,
            Some(Message::Click(Square::E2))
        ));
        let motion = canvas::Event::Mouse(mouse::Event::CursorMoved { position: to });
        let _ = board.update(&mut state, &motion, bounds, cursor(to));
        assert!(state.dragging);
        let release = canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        let action = board
            .update(&mut state, &release, bounds, cursor(to))
            .unwrap();
        assert!(matches!(
            action.into_inner().0,
            Some(Message::Drag(Square::E2, Square::E4))
        ));
        assert!(!state.dragging);
        assert!(state.pressed.is_none());
    }

    #[test]
    fn game_review_does_not_interrupt_a_live_engine_move() {
        // In Play, a game-review message is ignored outright.
        let mut app = App::default();
        app.play.stockfish.game.play_uci("e2e4").unwrap();
        app.busy = true;
        let cancel = Arc::new(AtomicBool::new(false));
        app.search_cancel = Some(Arc::clone(&cancel));
        let generation = app.generation;
        let _ = app.update(Message::AnalyzeGame);
        assert!(app.busy);
        assert_eq!(app.generation, generation);
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(app.analysis.report.is_none());
        assert!(app.analysis.game.moves().is_empty());
        // In Analysis, a busy engine task blocks starting a game review.
        let mut app = App::default();
        let _ = app.update(Message::Navigate(Workspace::Analysis));
        app.analysis.game.play_uci("e2e4").unwrap();
        app.busy = true;
        let cancel = Arc::new(AtomicBool::new(false));
        app.search_cancel = Some(Arc::clone(&cancel));
        let generation = app.generation;
        let _ = app.update(Message::AnalyzeGame);
        assert!(app.busy);
        assert_eq!(app.generation, generation);
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(app.analysis.report.is_none());
        assert!(app.notice.contains("wait for the engine"));
    }

    #[test]
    fn game_report_review_and_cancellation_keep_position_safe() {
        let mut app = App::default();
        let _ = app.update(Message::Navigate(Workspace::Analysis));
        app.analysis.game.play_uci("e2e4").unwrap();
        app.analysis.game.play_uci("e7e5").unwrap();
        let final_fen = app.analysis.game.fen();
        app.analysis.report = Some(sample_report());
        let _ = app.update(Message::ReportMove(0));
        assert_eq!(app.game().fen(), Game::default().fen());
        assert_eq!(app.hint.as_ref().unwrap().best_move, "d2d4");
        assert!(app.analysis.report.is_some());
        assert!(app.review().is_some());
        let _ = app.update(Message::Review(2));
        assert_eq!(app.game().fen(), final_fen);
        assert!(app.review().is_none());
        // Returning to the latest ply in Analysis starts a fresh position search.
        assert!(app.busy);
        let cancel = Arc::new(AtomicBool::new(false));
        app.search_cancel = Some(Arc::clone(&cancel));
        app.report_progress = Some(Arc::new(AtomicUsize::new(1)));
        let _ = app.update(Message::CancelAnalysis);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(app.report_progress.is_none());
        assert!(!app.busy);
        assert!(app.hint.is_none());
        let _ = app.update(Message::New);
        assert!(app.analysis.report.is_none());
        assert_eq!(app.game().fen(), Game::default().fen());
        assert!(app.game().moves().is_empty());
    }

    #[test]
    fn review_preserves_future_and_blocks_accidental_moves() {
        let mut app = App::default();
        app.play.stockfish.game.play_uci("e2e4").unwrap();
        app.play.stockfish.game.play_uci("e7e5").unwrap();
        let final_fen = app.play.stockfish.game.fen();
        let _ = app.update(Message::Review(0));
        assert_eq!(app.game().fen(), Game::default().fen());
        assert!(app.review().is_some());
        let _ = app.update(Message::Drag(Square::D2, Square::D4));
        assert_eq!(app.game().fen(), Game::default().fen());
        let _ = app.update(Message::Review(1));
        assert_eq!(app.game().moves(), ["e4"]);
        let _ = app.update(Message::Review(2));
        assert_eq!(app.game().fen(), final_fen);
        assert!(app.review().is_none());
    }

    #[test]
    fn undo_takes_back_human_and_engine_moves_and_cancels_search() {
        let mut app = App::default();
        app.play.stockfish.game.play_uci("e2e4").unwrap();
        app.play.stockfish.game.play_uci("e7e5").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        app.search_cancel = Some(Arc::clone(&cancel));
        app.busy = true;
        let old_generation = app.generation;
        let _ = app.update(Message::Undo);
        assert_eq!(app.game().fen(), Game::default().fen());
        assert!(cancel.load(Ordering::Relaxed));
        assert!(!app.busy);
        assert_ne!(app.generation, old_generation);
        let _ = app.update(Message::Engine(old_generation, Err("stale".into())));
        assert_eq!(app.notice, "Move undone");
    }

    #[test]
    fn local_game_endings_and_undo_do_not_start_the_engine() {
        let mut app = App::default();
        app.play.active = PlayKind::Local;
        let _ = app.update(Message::MoveTextChanged("e2e4".into()));
        let _ = app.update(Message::SubmitMove);
        let _ = app.update(Message::MoveTextChanged("e7e5".into()));
        let _ = app.update(Message::SubmitMove);
        assert_eq!(app.game().moves(), ["e4", "e5"]);
        assert!(!app.busy);
        let _ = app.update(Message::RequestDraw);
        assert_eq!(app.confirmation, Some(Confirmation::AgreeDraw));
        let _ = app.update(Message::CancelResult);
        assert!(!app.game().is_game_over());
        let _ = app.update(Message::RequestResign);
        assert_eq!(app.confirmation, Some(Confirmation::Resign(Side::White)));
        let _ = app.update(Message::ConfirmResult);
        assert_eq!(app.game().result(), "0-1");
        let _ = app.update(Message::Undo);
        assert!(!app.game().is_game_over());
        assert_eq!(app.game().moves().len(), 2);
        assert!(!app.busy);
        assert_eq!(app.play.local.last_archived_pgn, None);
    }

    #[test]
    fn fen_input_keeps_game_on_error_and_loads_valid_position() {
        let mut app = App::default();
        app.play.active = PlayKind::Local;
        let original = app.play.local.game.fen();
        let _ = app.update(Message::FenChanged("bad fen".into()));
        let _ = app.update(Message::LoadFen);
        assert_eq!(app.game().fen(), original);
        let fen = "r3k2r/8/8/8/8/8/8/R3K2R w KQkq - 0 1";
        let _ = app.update(Message::FenChanged(fen.into()));
        let _ = app.update(Message::LoadFen);
        assert_eq!(app.game().fen(), fen);
        assert_eq!(app.play.stockfish.game.fen(), Game::default().fen());
        assert!(!app.busy);
    }

    #[test]
    fn local_clock_blocks_paused_moves_switches_and_pauses_for_review() {
        let mut app = App::default();
        app.play.active = PlayKind::Local;
        let _ = app.update(Message::ClockPreset(ClockPreset::ThreePlusTwo));
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        assert!(app.game().moves().is_empty());
        let _ = app.update(Message::ClockToggle);
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        assert_eq!(app.game().moves(), ["e4"]);
        assert_eq!(app.play.local.clock.running_side(), Some(Side::Black));
        let _ = app.update(Message::Review(0));
        assert_eq!(app.play.local.clock.running_side(), None);
        let _ = app.update(Message::Review(1));
        assert_eq!(app.play.local.clock.running_side(), None);
        let _ = app.update(Message::Undo);
        assert_eq!(
            app.play.local.clock.remaining(Side::White),
            Duration::from_secs(180)
        );
        assert_eq!(app.play.local.clock.running_side(), None);
    }

    #[test]
    fn clock_flags_before_accepting_a_late_move() {
        let mut app = App::default();
        app.play.active = PlayKind::Local;
        app.play.local.clock = Clock::new(ClockPreset::ThreePlusTwo);
        app.play
            .local
            .clock
            .start(Side::White, Instant::now() - Duration::from_secs(181));
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        assert!(app.game().moves().is_empty());
        assert_eq!(app.game().result(), "0-1");
        assert!(app.game().is_game_over());
        assert!(app.notice.contains("ran out of time"));
    }

    #[test]
    fn update_result_is_independent_of_game_state() {
        let mut app = App::default();
        app.update_checking = true;
        let _ = app.update(Message::UpdateChecked(Ok(UpdateStatus::Available(
            "1.0.0".into(),
        ))));
        assert!(!app.update_checking);
        assert!(matches!(
            app.update_status,
            Some(Ok(UpdateStatus::Available(_)))
        ));
        assert_eq!(app.game().fen(), Game::default().fen());
    }

    #[test]
    fn separate_analysis_preserves_the_game_and_cancels_stale_search() {
        let mut app = App::default();
        app.play.active = PlayKind::Local;
        app.play.local.game.play_uci("e2e4").unwrap();
        let live_fen = app.play.local.game.fen();
        let cancel = Arc::new(AtomicBool::new(false));
        app.search_cancel = Some(Arc::clone(&cancel));
        app.busy = true;
        let old_generation = app.generation;
        let _ = app.update(Message::Navigate(Workspace::Analysis));
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(app.workspace, Workspace::Analysis);
        assert!(!app.busy);
        assert!(app.analysis.game.moves().is_empty());
        let _ = app.update(Message::Drag(Square::D2, Square::D4));
        assert_eq!(app.analysis.game.moves(), ["d4"]);
        assert_eq!(app.play.local.game.moves(), ["e4"]);
        assert!(app.busy);
        let _ = app.update(Message::Engine(old_generation, Err("stale".into())));
        let _ = app.update(Message::Navigate(Workspace::Settings));
        let _ = app.update(Message::Navigate(Workspace::Play));
        assert_eq!(app.workspace, Workspace::Play);
        assert_eq!(app.game().fen(), live_fen);
        assert_eq!(app.play.active, PlayKind::Local);
        assert!(!app.busy);
        let _ = app.update(Message::Navigate(Workspace::Analysis));
        assert_eq!(app.analysis.game.moves(), ["d4"]);
    }

    #[test]
    fn completed_games_are_archived_once_and_open_for_analysis() {
        let mut app = App::default();
        app.play.active = PlayKind::Local;
        let dir = temp_dir("history");
        app.archive_dir = Some(dir.clone());
        app.play.local.game.play_uci("e2e4").unwrap();
        let _ = app.update(Message::RequestDraw);
        let _ = app.update(Message::ConfirmResult);
        let _ = app.update(Message::Flip);
        assert_eq!(archive::load(&dir).unwrap().0.len(), 1);
        let _ = app.update(Message::Navigate(Workspace::History));
        assert_eq!(app.archive_entries.len(), 1);
        let _ = app.update(Message::OpenArchived(0));
        assert_eq!(app.workspace, Workspace::Analysis);
        assert_eq!(app.game().result(), "1/2-1/2");
        assert_eq!(app.analysis.game.result(), "1/2-1/2");
        let _ = app.update(Message::Undo);
        assert!(!app.game().is_game_over());
        assert!(app.play.local.game.is_game_over());
        let _ = app.update(Message::Navigate(Workspace::Play));
        assert!(app.game().is_game_over());
        assert_eq!(archive::load(&dir).unwrap().0.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn all_screens_construct_at_narrow_and_maximized_sizes() {
        let mut app = App::default();
        let sizes = [
            Size::new(520.0, 500.0),
            Size::new(1200.0, 800.0),
            Size::new(1920.0, 1080.0),
        ];
        for size in sizes {
            for workspace in [
                Workspace::Play,
                Workspace::Analysis,
                Workspace::History,
                Workspace::Settings,
            ] {
                app.workspace = workspace;
                for kind in [PlayKind::Stockfish, PlayKind::Local] {
                    app.play.active = kind;
                    for tab in [PanelTab::Moves, PanelTab::Actions, PanelTab::Position] {
                        app.panel_tab = tab;
                        let _ = app.layout(size);
                    }
                }
            }
        }
        app.workspace = Workspace::Play;
        app.panel_tab = PanelTab::Moves;
        for confirmation in [
            Confirmation::ReplaceAnalysis,
            Confirmation::Resign(Side::White),
            Confirmation::AgreeDraw,
        ] {
            app.confirmation = Some(confirmation);
            for tab in [PanelTab::Moves, PanelTab::Actions] {
                app.panel_tab = tab;
                for size in sizes {
                    let _ = app.layout(size);
                }
            }
        }
        app.confirmation = Some(Confirmation::ReplaceAnalysis);
        app.pending_promotion = Some((Square::A7, Square::A8));
        for size in sizes {
            let _ = app.layout(size);
        }
    }

    #[test]
    fn engine_reply_is_applied_and_error_is_shown() {
        let mut app = App::default();
        app.play.stockfish.game.play_uci("e2e4").unwrap();
        app.busy = true;
        let _ = app.update(Message::Engine(
            app.generation,
            Ok(Analysis {
                best_move: "e7e5".into(),
                score: "0.00".into(),
                depth: 4,
            }),
        ));
        assert_eq!(app.game().moves(), ["e4", "e5"]);
        assert!(!app.busy);
        let _ = app.update(Message::Engine(
            app.generation,
            Err("engine unavailable".into()),
        ));
        assert_eq!(app.notice, "engine unavailable");
    }

    // ----- state foundation: workspace isolation and panel/board coherence -----

    #[test]
    fn board_clicks_and_panel_fields_read_the_same_session() {
        let mut app = App::default();
        let _ = app.update(Message::PlayKind(PlayKind::Local));
        let _ = app.update(Message::Click(Square::E2));
        assert_eq!(app.selected, Some(Square::E2));
        assert!(app.game().legal_targets(Square::E2).contains(&Square::E4));
        let _ = app.update(Message::Click(Square::E4));
        assert_eq!(app.selected, None);
        assert_eq!(app.game().moves(), ["e4"]);
        assert_eq!(app.full_game().numbered_moves(), ["1. e4"]);
        assert_eq!(app.current_ply(), 1);
        assert_eq!(app.notice, "Black to move");
        // The move belongs to the Local session; the Stockfish session is untouched.
        assert!(app.play.stockfish.game.moves().is_empty());
    }

    #[test]
    fn play_kinds_keep_separate_games_boards_and_orientation() {
        let mut app = App::default();
        // Stockfish session: White plays e4, then Stockfish starts thinking.
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        assert_eq!(app.game().moves(), ["e4"]);
        assert!(app.busy);
        let _ = app.update(Message::Flip);
        assert!(app.flipped());
        let _ = app.update(Message::PlayKind(PlayKind::Local));
        assert_eq!(app.play.active, PlayKind::Local);
        assert!(!app.busy);
        assert_eq!(app.game().fen(), Game::default().fen());
        assert!(!app.flipped());
        // Local session gets its own game and its own orientation.
        let _ = app.update(Message::Flip);
        let _ = app.update(Message::Drag(Square::D2, Square::D4));
        assert_eq!(app.game().moves(), ["d4"]);
        assert!(app.flipped());
        let _ = app.update(Message::PlayKind(PlayKind::Stockfish));
        assert_eq!(app.game().moves(), ["e4"]);
        assert!(app.flipped());
        assert!(app.busy, "returning to Stockfish resumes its pending reply");
        assert_eq!(app.play.local.game.moves(), ["d4"]);
    }

    #[test]
    fn switching_game_type_pauses_the_local_clock_without_losing_time() {
        let mut app = App::default();
        let _ = app.update(Message::PlayKind(PlayKind::Local));
        let _ = app.update(Message::ClockPreset(ClockPreset::ThreePlusTwo));
        let _ = app.update(Message::ClockToggle);
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        assert_eq!(app.play.local.clock.running_side(), Some(Side::Black));
        let _ = app.update(Message::PlayKind(PlayKind::Stockfish));
        assert_eq!(app.play.local.clock.running_side(), None);
        assert_eq!(app.play.local.game.moves(), ["e4"]);
        let _ = app.update(Message::PlayKind(PlayKind::Local));
        assert_eq!(app.play.local.game.moves(), ["e4"]);
        assert!(app.play.local.clock.enabled());
        assert_eq!(app.play.local.clock.running_side(), None);
        // Starting a new Stockfish game must not reset the hidden Local session.
        let _ = app.update(Message::PlayKind(PlayKind::Stockfish));
        let _ = app.update(Message::New);
        assert!(app.play.local.clock.enabled());
        assert_eq!(app.play.local.game.moves(), ["e4"]);
        assert!(app.play.stockfish.game.moves().is_empty());
    }

    #[test]
    fn play_as_only_resets_an_unstarted_game() {
        let mut app = App::default();
        // Selecting the current side again is never a reset.
        let _ = app.update(Message::Player(Player::White));
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        assert_eq!(app.game().moves(), ["e4"]);
        let _ = app.update(Message::Player(Player::White));
        assert_eq!(app.game().moves(), ["e4"]);
        // A started game refuses a side change instead of silently discarding it.
        let _ = app.update(Message::Player(Player::Black));
        assert_eq!(app.game().moves(), ["e4"]);
        assert_eq!(app.play.stockfish.player, Player::White);
        assert!(!app.flipped());
        assert!(app.notice.contains("new game"));
    }

    #[test]
    fn play_as_change_before_the_first_move_starts_a_fresh_game() {
        let mut app = App::default();
        let _ = app.update(Message::Player(Player::Black));
        assert_eq!(app.play.stockfish.player, Player::Black);
        assert!(app.flipped());
        assert!(app.game().moves().is_empty());
        assert_eq!(app.game().fen(), Game::default().fen());
        assert!(app.busy, "Stockfish moves first as White");
        let old_generation = app.generation;
        let _ = app.update(Message::Player(Player::White));
        assert_eq!(app.play.stockfish.player, Player::White);
        assert!(!app.flipped());
        assert!(!app.busy);
        assert_ne!(app.generation, old_generation);
        assert!(app.game().moves().is_empty());
        assert!(app.notice.contains("you play White"));
        // The Local session is a different game and was never involved.
        assert_eq!(app.play.local.game.moves().len(), 0);
    }

    #[test]
    fn copy_to_analysis_is_explicit_and_confirms_before_replacing_work() {
        let mut app = App::default();
        let _ = app.update(Message::PlayKind(PlayKind::Local));
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        let _ = app.update(Message::Drag(Square::E7, Square::E5));
        let _ = app.update(Message::Drag(Square::D2, Square::D4));
        // Navigating to Analysis never copies Play state by itself.
        let _ = app.update(Message::Navigate(Workspace::Analysis));
        assert!(app.analysis.game.moves().is_empty());
        assert_eq!(app.play.local.game.moves(), ["e4", "e5", "d4"]);
        let _ = app.update(Message::Navigate(Workspace::Play));
        // First copy: Analysis is untouched, so it happens immediately.
        let _ = app.update(Message::CopyToAnalysis);
        assert_eq!(app.workspace, Workspace::Analysis);
        assert_eq!(app.analysis.game.moves(), ["e4", "e5", "d4"]);
        assert_eq!(app.play.local.game.moves(), ["e4", "e5", "d4"]);
        assert!(!app.busy);
        // Work done in Analysis is kept when visiting Play and must be confirmed over.
        let _ = app.update(Message::Drag(Square::E5, Square::D4));
        assert_eq!(app.analysis.game.moves(), ["e4", "e5", "d4", "exd4"]);
        let _ = app.update(Message::Navigate(Workspace::Play));
        let _ = app.update(Message::CopyToAnalysis);
        assert_eq!(app.workspace, Workspace::Play);
        assert_eq!(app.confirmation, Some(Confirmation::ReplaceAnalysis));
        assert_eq!(app.analysis.game.moves(), ["e4", "e5", "d4", "exd4"]);
        let _ = app.update(Message::CancelResult);
        assert_eq!(app.confirmation, None);
        assert_eq!(app.analysis.game.moves(), ["e4", "e5", "d4", "exd4"]);
        // Like every confirmation, the pending replace prompt blocks board edits
        // until it is answered; cancelling keeps both sessions as they were.
        let _ = app.update(Message::CopyToAnalysis);
        assert_eq!(app.confirmation, Some(Confirmation::ReplaceAnalysis));
        let _ = app.update(Message::Drag(Square::E5, Square::D4));
        assert_eq!(app.confirmation, Some(Confirmation::ReplaceAnalysis));
        assert_eq!(app.play.local.game.moves(), ["e4", "e5", "d4"]);
        assert_eq!(app.analysis.game.moves(), ["e4", "e5", "d4", "exd4"]);
        let _ = app.update(Message::CancelResult);
        assert_eq!(app.confirmation, None);
        let _ = app.update(Message::Drag(Square::E5, Square::D4));
        assert_eq!(app.play.local.game.moves(), ["e4", "e5", "d4", "exd4"]);
        // Confirming replaces only the Analysis board.
        let _ = app.update(Message::CopyToAnalysis);
        assert_eq!(app.confirmation, Some(Confirmation::ReplaceAnalysis));
        let _ = app.update(Message::ConfirmResult);
        assert_eq!(app.workspace, Workspace::Analysis);
        assert_eq!(app.confirmation, None);
        assert_eq!(app.analysis.game.moves(), ["e4", "e5", "d4", "exd4"]);
        assert!(app.analysis.review.is_none());
        assert!(app.analysis.report.is_none());
        assert_eq!(app.play.local.game.moves(), ["e4", "e5", "d4", "exd4"]);
    }

    #[test]
    fn workspace_switches_clear_transient_state_but_keep_session_state() {
        let mut app = App::default();
        let _ = app.update(Message::PlayKind(PlayKind::Local));
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        app.selected = Some(Square::D2);
        app.pending_promotion = Some((Square::A7, Square::A8));
        app.confirmation = Some(Confirmation::Resign(Side::White));
        app.hint = Some(Analysis {
            best_move: "d2d4".into(),
            score: "0.30".into(),
            depth: 4,
        });
        let generation = app.generation;
        let _ = app.update(Message::Navigate(Workspace::Analysis));
        assert_eq!(app.selected, None);
        assert_eq!(app.pending_promotion, None);
        assert_eq!(app.confirmation, None);
        assert!(app.hint.is_none());
        assert_ne!(app.generation, generation);
        assert_eq!(app.play.local.game.moves(), ["e4"]);
        let _ = app.update(Message::Navigate(Workspace::History));
        assert_eq!(app.selected, None);
        let _ = app.update(Message::Navigate(Workspace::Play));
        assert_eq!(app.selected, None);
        assert_eq!(app.pending_promotion, None);
        assert_eq!(app.confirmation, None);
        assert!(app.hint.is_none());
        assert_eq!(app.game().moves(), ["e4"]);
        assert_eq!(app.workspace, Workspace::Play);
    }

    #[test]
    fn pending_resign_does_not_survive_leaving_play() {
        let mut app = App::default();
        let _ = app.update(Message::PlayKind(PlayKind::Local));
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        let _ = app.update(Message::RequestResign);
        assert_eq!(app.confirmation, Some(Confirmation::Resign(Side::Black)));
        let _ = app.update(Message::Navigate(Workspace::History));
        assert_eq!(app.confirmation, None);
        let _ = app.update(Message::ConfirmResult);
        assert!(!app.play.local.game.is_game_over());
        let _ = app.update(Message::Navigate(Workspace::Play));
        assert_eq!(app.confirmation, None);
        assert!(!app.game().is_game_over());
    }

    #[test]
    fn opening_an_archived_game_does_not_clobber_play_or_history_lists() {
        let mut app = App::default();
        let dir = temp_dir("archived");
        app.archive_dir = Some(dir.clone());
        let _ = app.update(Message::PlayKind(PlayKind::Local));
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        let _ = app.update(Message::RequestResign);
        let _ = app.update(Message::ConfirmResult);
        assert_eq!(archive::load(&dir).unwrap().0.len(), 1);
        // A live Stockfish game is in progress when History is opened.
        let _ = app.update(Message::PlayKind(PlayKind::Stockfish));
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        let live_fen = app.game().fen();
        let _ = app.update(Message::Navigate(Workspace::History));
        let _ = app.update(Message::OpenArchived(0));
        assert_eq!(app.workspace, Workspace::Analysis);
        assert_eq!(app.analysis.game.result(), "1-0");
        assert_eq!(app.play.stockfish.game.fen(), live_fen);
        assert!(app.play.local.game.is_game_over());
        let _ = app.update(Message::Navigate(Workspace::Play));
        assert_eq!(app.game().fen(), live_fen);
        assert_eq!(app.play.active, PlayKind::Stockfish);
        assert_eq!(archive::load(&dir).unwrap().0.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resuming_a_session_replaces_only_its_own_game_type() {
        let mut app = App::default();
        let dir = temp_dir("resume");
        app.session_dir = Some(dir.clone());
        let _ = app.update(Message::PlayKind(PlayKind::Local));
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        let saved_local = app.play.local.game.fen();
        let _ = app.update(Message::SaveSession);
        let _ = app.update(Message::PlayKind(PlayKind::Stockfish));
        let _ = app.update(Message::Drag(Square::D2, Square::D4));
        let live_stockfish = app.play.stockfish.game.clone();
        let _ = app.update(Message::Navigate(Workspace::History));
        assert_eq!(app.session_entries.len(), 1);
        let _ = app.update(Message::RequestResume(0));
        assert_eq!(app.pending_resume, Some(0));
        let _ = app.update(Message::ConfirmResume);
        assert_eq!(app.workspace, Workspace::Play);
        assert_eq!(app.play.active, PlayKind::Local);
        assert_eq!(app.play.local.game.fen(), saved_local);
        assert_eq!(app.play.stockfish.game.fen(), live_stockfish.fen());
        assert_eq!(app.play.stockfish.game.moves(), ["d4"]);
        assert!(!app.busy);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn depth_belongs_to_the_workspace_and_invalidates_its_review() {
        let mut app = App::default();
        let _ = app.update(Message::Navigate(Workspace::Analysis));
        app.analysis.game.play_uci("e2e4").unwrap();
        app.analysis.report = Some(sample_report());
        let _ = app.update(Message::Depth(14));
        assert_eq!(app.analysis.depth, 14);
        assert!(app.analysis.report.is_none());
        assert_eq!(app.play.stockfish.depth, 10);
        let _ = app.update(Message::Depth(14));
        let _ = app.update(Message::Navigate(Workspace::Play));
        let _ = app.update(Message::Depth(6));
        assert_eq!(app.play.stockfish.depth, 6);
        assert_eq!(app.analysis.depth, 14);
        assert_eq!(app.play.local.depth, 10);
        let _ = app.update(Message::Depth(0));
        assert_eq!(app.play.stockfish.depth, 6);
    }

    #[test]
    fn stale_review_results_and_mismatched_report_rows_are_rejected() {
        let mut app = App::default();
        let _ = app.update(Message::Navigate(Workspace::Analysis));
        app.analysis.game.play_uci("e2e4").unwrap();
        app.analysis.game.play_uci("e7e5").unwrap();
        let generation = app.generation;
        let _ = app.update(Message::Report(generation, Ok(sample_report())));
        assert!(app.analysis.report.is_some());
        // A line change cancels and invalidates the review that was running.
        let stale = app.generation;
        let _ = app.update(Message::Drag(Square::D2, Square::D4));
        assert!(app.analysis.report.is_none());
        let _ = app.update(Message::Report(stale, Ok(sample_report())));
        assert!(app.analysis.report.is_none());
        // A report row that does not fit the board is dropped instead of moving the board.
        let mut long = sample_report();
        for _ in 0..4 {
            long.moves.push(sample_review("1. e4", "d2d4"));
        }
        app.analysis.report = Some(long);
        let before = app.game().fen();
        let _ = app.update(Message::ReportMove(4));
        assert!(app.analysis.report.is_none());
        assert!(app.analysis.review.is_none());
        assert_eq!(app.game().fen(), before);
        assert!(app.hint.is_none());
        assert!(app.notice.contains("no longer matches"));
    }

    #[test]
    fn position_hint_is_cleared_when_the_board_changes() {
        let mut app = App::default();
        let _ = app.update(Message::Navigate(Workspace::Analysis));
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        let generation = app.generation;
        let _ = app.update(Message::Engine(
            generation,
            Ok(Analysis {
                best_move: "e7e5".into(),
                score: "0.30".into(),
                depth: 8,
            }),
        ));
        assert_eq!(app.hint.as_ref().unwrap().best_move, "e7e5");
        // Analysis never auto-plays the engine's suggestion.
        assert_eq!(app.game().moves(), ["e4"]);
        assert!(!app.busy);
        let _ = app.update(Message::Drag(Square::E7, Square::E5));
        assert_eq!(app.game().moves(), ["e4", "e5"]);
        assert!(app.hint.is_none());
    }

    #[test]
    fn opening_a_pgn_replaces_state_only_when_a_game_is_returned() {
        let mut app = App::default();
        let _ = app.update(Message::PlayKind(PlayKind::Local));
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        app.play.local.flipped = true;
        app.selected = Some(Square::D2);
        // Cancelling the file dialog leaves the game, selection and clock untouched.
        let _ = app.update(Message::Opened(Ok(None)));
        assert_eq!(app.game().moves(), ["e4"]);
        assert_eq!(app.selected, Some(Square::D2));
        assert!(app.flipped());
        assert!(!app.busy);
        let loaded = Game::from_pgn(b"1. d4 d5 2. c4 *").unwrap();
        let _ = app.update(Message::Opened(Ok(Some(Box::new(loaded)))));
        assert_eq!(app.workspace, Workspace::Play);
        assert_eq!(app.game().moves(), ["d4", "d5", "c4"]);
        assert_eq!(app.selected, None);
        assert_eq!(app.notice, "PGN loaded");
        assert!(app.play.stockfish.game.moves().is_empty());
        let _ = app.update(Message::Opened(Err("broken".into())));
        assert!(app.notice.contains("broken"));
        assert_eq!(app.game().moves(), ["d4", "d5", "c4"]);
    }

    #[test]
    fn review_cursor_matches_the_board_and_move_list() {
        let mut app = App::default();
        let _ = app.update(Message::PlayKind(PlayKind::Local));
        let _ = app.update(Message::Drag(Square::E2, Square::E4));
        let _ = app.update(Message::Drag(Square::E7, Square::E5));
        let _ = app.update(Message::Drag(Square::G1, Square::F3));
        assert_eq!(app.current_ply(), 3);
        let _ = app.update(Message::Review(1));
        assert_eq!(app.current_ply(), 1);
        assert_eq!(app.total_plies(), 3);
        assert_eq!(app.game().moves(), ["e4"]);
        assert_eq!(app.full_game().moves(), ["e4", "e5", "Nf3"]);
        assert_eq!(
            app.full_game().numbered_moves(),
            ["1. e4", "1... e5", "2. Nf3"]
        );
        assert!(app.notice.contains("Reviewing move 1 of 3"));
        // Board edits are ignored until the cursor returns to the latest move.
        let _ = app.update(Message::Drag(Square::D2, Square::D4));
        assert_eq!(app.game().moves(), ["e4"]);
        // The ">" button moves one ply forward in the full line.
        let _ = app.update(Message::Review(
            (app.current_ply() + 1).min(app.total_plies()),
        ));
        assert_eq!(app.current_ply(), 2);
        assert_eq!(app.game().moves(), ["e4", "e5"]);
        assert!(app.review().is_some());
        let _ = app.update(Message::Review(app.total_plies()));
        assert_eq!(app.current_ply(), 3);
        assert!(app.review().is_none());
        assert_eq!(app.game().moves(), ["e4", "e5", "Nf3"]);
    }

    #[test]
    fn draw_claim_is_refused_while_reviewing() {
        let mut app = App::default();
        let _ = app.update(Message::PlayKind(PlayKind::Local));
        for mv in [
            "g1f3", "g8f6", "f3g1", "f6g8", "g1f3", "g8f6", "f3g1", "f6g8",
        ] {
            let _ = app.update(Message::MoveTextChanged(mv.into()));
            let _ = app.update(Message::SubmitMove);
        }
        assert_eq!(app.game().moves().len(), 8);
        assert!(app.game().can_claim_repetition());
        let _ = app.update(Message::Review(0));
        let _ = app.update(Message::ClaimRepetition);
        assert!(!app.game().is_game_over());
        assert!(app.play.local.game.moves().is_empty());
        assert!(app.notice.contains("Cannot claim a draw"));
        let _ = app.update(Message::Review(8));
        assert!(app.review().is_none());
        let _ = app.update(Message::ClaimRepetition);
        assert!(app.game().is_game_over());
        assert_eq!(app.game().result(), "1/2-1/2");
        assert_eq!(app.notice, "Draw claimed by threefold repetition");
    }
}
