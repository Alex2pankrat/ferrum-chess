//! Iced MVU multi-window application and interactive board.
//!
//! Every top-level destination is a real native window owned by [`App::windows`]:
//! Play vs Stockfish, Local game, Analysis and Library (History + Settings).
//! Each window owns its game/session state, its transient interaction state and
//! at most one in-flight engine task. Asynchronous results are addressed to the
//! window that started them and carry that window's generation counter.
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
    window, Color, Element, Length, Point, Rectangle, Renderer, Size, Subscription, Task, Theme,
};
use std::{
    collections::HashMap,
    fmt,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

pub fn run() -> iced::Result {
    iced::daemon(App::boot, App::update, App::view)
        .title(App::title)
        .subscription(App::subscription)
        .theme(app_theme())
        .run()
}

fn app_theme() -> Theme {
    Theme::custom(
        "Ferrum",
        iced::theme::Palette {
            background: Color::from_rgb8(20, 25, 27),
            text: Color::from_rgb8(235, 238, 229),
            primary: Color::from_rgb8(142, 181, 123),
            success: Color::from_rgb8(142, 181, 123),
            warning: Color::from_rgb8(226, 182, 98),
            danger: Color::from_rgb8(202, 100, 96),
        },
    )
}

const DEPTH_OPTIONS: [u32; 7] = [4, 6, 8, 10, 12, 14, 16];

/// The kind of native window; at most one window of each kind is open at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum WindowKind {
    Stockfish,
    Local,
    Analysis,
    Library,
}
impl WindowKind {
    fn title(self) -> &'static str {
        match self {
            Self::Stockfish => "Play vs Stockfish",
            Self::Local => "Local game",
            Self::Analysis => "Analysis",
            Self::Library => "Library",
        }
    }
    /// Label stored in archived game records.
    fn label(self) -> &'static str {
        match self {
            Self::Stockfish => "Stockfish",
            Self::Local => "Local",
            Self::Analysis => "Analysis",
            Self::Library => "Library",
        }
    }
}
impl fmt::Display for WindowKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.title())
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

/// A prompt that must be answered before the window accepts another board action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confirmation {
    Resign(Side),
    AgreeDraw,
    /// An incoming game would replace existing work in the Analysis window.
    ReplaceAnalysis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelTab {
    Moves,
    Actions,
    Position,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryTab {
    History,
    Settings,
}

/// An explicit copy from a Play window waiting for confirmation in Analysis.
#[derive(Debug, Clone)]
struct PendingCopy {
    game: Game,
    flipped: bool,
}

/// Per-window interaction state and the single in-flight task of a board window.
#[derive(Debug)]
struct BoardUi {
    selected: Option<Square>,
    pending_promotion: Option<(Square, Square)>,
    confirmation: Option<Confirmation>,
    busy: bool,
    search_cancel: Option<Arc<AtomicBool>>,
    report_progress: Option<Arc<AtomicUsize>>,
    generation: u64,
    hint: Option<Analysis>,
    notice: String,
    panel_tab: PanelTab,
    move_input: String,
    fen_input: String,
}
impl Default for BoardUi {
    fn default() -> Self {
        Self {
            selected: None,
            pending_promotion: None,
            confirmation: None,
            busy: false,
            search_cancel: None,
            report_progress: None,
            generation: 0,
            hint: None,
            notice: "Choose a piece to see legal moves".into(),
            panel_tab: PanelTab::Moves,
            move_input: String::new(),
            fen_input: String::new(),
        }
    }
}
impl BoardUi {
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
}

/// One Play window (Stockfish or local). `game` is the position on the board;
/// while reviewing, `review` holds the full line and `game` is an earlier ply.
#[derive(Debug)]
struct PlayWindow {
    kind: WindowKind,
    game: Game,
    review: Option<Game>,
    player: Player,
    flipped: bool,
    depth: u32,
    clock: Clock,
    last_archived_pgn: Option<String>,
    ui: BoardUi,
}
impl PlayWindow {
    fn new(kind: WindowKind) -> Self {
        Self {
            kind,
            game: Game::default(),
            review: None,
            player: Player::White,
            flipped: false,
            depth: 10,
            clock: Clock::default(),
            last_archived_pgn: None,
            ui: BoardUi::default(),
        }
    }
    fn is_local(&self) -> bool {
        self.kind == WindowKind::Local
    }
    fn is_stockfish(&self) -> bool {
        self.kind == WindowKind::Stockfish
    }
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
    fn clock_allows_move(&self) -> bool {
        !self.is_local()
            || !self.clock.enabled()
            || self.clock.running_side() == Some(self.game.position.side_to_move())
    }
    fn sync_clock(&mut self) {
        if !self.is_local() || self.review.is_some() || self.game.is_game_over() {
            self.clock.pause();
            return;
        }
        if let Some(side) = self.clock.sync(Instant::now()) {
            if self.game.flag(side).is_ok() {
                self.ui.invalidate();
                self.ui.notice =
                    format!("{side:?} ran out of time. Result: {}", self.game.result());
            }
        }
    }
    fn clock_after_move(&mut self, moved: Side) {
        if self.is_local() {
            self.clock.completed_move(moved, Instant::now());
            if self.game.is_game_over() {
                self.clock.pause();
            }
        }
    }
    fn search(&mut self, id: window::Id) -> Task<Message> {
        if self.game.is_game_over() {
            self.ui.notice = format!("Game over: {}", self.game.result());
            return Task::none();
        }
        let generation = self.ui.generation;
        let fen = self.game.initial_fen();
        let moves = self.game.uci_moves();
        let depth = self.depth;
        let cancel = Arc::new(AtomicBool::new(false));
        self.ui.busy = true;
        self.ui.notice = "Stockfish is thinking…".into();
        self.ui.search_cancel = Some(Arc::clone(&cancel));
        Task::perform(
            worker(move || engine::analyze_history_with_cancel(fen, moves, depth, cancel)),
            move |result| {
                Message::Window(
                    id,
                    WindowMessage::Engine(generation, result.and_then(std::convert::identity)),
                )
            },
        )
    }
    fn maybe_search(&mut self, id: window::Id) -> Task<Message> {
        if self.game.is_game_over() {
            self.ui.notice = format!("Game over: {}", self.game.result());
            return Task::none();
        }
        if self.is_stockfish()
            && self.review.is_none()
            && self.game.position.side_to_move() != self.player.side()
        {
            return self.search(id);
        }
        Task::none()
    }
    /// Move the board cursor to `ply` of the full line.
    fn review_ply(&mut self, ply: usize) -> bool {
        self.clock.pause();
        let full_game = self.full_game().clone();
        let Some(position) = full_game.at_ply(ply) else {
            return false;
        };
        let total = full_game.moves().len();
        self.ui.invalidate();
        self.game = position;
        self.review = (ply < total).then_some(full_game);
        self.ui.notice = if ply < total {
            format!("Reviewing move {ply} of {total} — return to the latest move to play")
        } else {
            "Latest position".into()
        };
        true
    }
    fn move_piece(&mut self, id: window::Id, from: Square, to: Square) -> Task<Message> {
        if self.ui.busy
            || !self.clock_allows_move()
            || self.ui.pending_promotion.is_some()
            || self.ui.confirmation.is_some()
            || self.game.is_game_over()
            || self.review.is_some()
            || (self.is_stockfish() && self.game.position.side_to_move() != self.player.side())
        {
            return Task::none();
        }
        let promotes = self.game.position.piece_on(from) == Some(Role::Pawn)
            && (to.to_string().ends_with('8') || to.to_string().ends_with('1'))
            && self.game.legal_targets(from).contains(&to);
        if promotes {
            self.ui.pending_promotion = Some((from, to));
            self.ui.notice = "Choose a piece for your pawn".into();
            return Task::none();
        }
        self.finish_move(id, from, to, Role::Queen)
    }
    fn finish_move(
        &mut self,
        id: window::Id,
        from: Square,
        to: Square,
        promotion: Role,
    ) -> Task<Message> {
        let was_over = self.game.is_game_over();
        self.sync_clock();
        if !was_over && self.game.is_game_over() {
            // The clock flagged during sync_clock, which already reported the result.
            return Task::none();
        }
        if self.game.is_game_over() || !self.clock_allows_move() {
            self.ui.notice = "Start the clock before moving".into();
            return Task::none();
        }
        let moved = self.game.position.side_to_move();
        match self.game.play(from, to, promotion) {
            Ok(()) => {
                self.clock_after_move(moved);
                self.review = None;
                self.ui.invalidate();
                self.ui.notice = format!("{:?} to move", self.game.position.side_to_move());
                self.maybe_search(id)
            }
            Err(_) => {
                self.ui.selected = (self.game.position.color_on(to)
                    == Some(self.game.position.side_to_move()))
                .then_some(to);
                Task::none()
            }
        }
    }
    /// Replace this window's game with a resumed session and restart the engine if needed.
    fn load_session(&mut self, session: Session, id: window::Id) -> Task<Message> {
        self.ui.invalidate();
        self.game = session.game;
        self.review = None;
        self.player = Player::from_side(session.player);
        self.flipped = session.flipped;
        self.depth = session.depth;
        self.clock = Clock::default();
        self.last_archived_pgn = None;
        self.ui.notice = "Session restored; clock is off".into();
        self.maybe_search(id)
    }
}

/// The Analysis window owns its line, cursor, engine depth, game review and hints.
#[derive(Debug)]
struct AnalysisWindow {
    game: Game,
    review: Option<Game>,
    report: Option<GameReport>,
    flipped: bool,
    depth: u32,
    pending_replace: Option<PendingCopy>,
    ui: BoardUi,
}
impl Default for AnalysisWindow {
    fn default() -> Self {
        Self {
            game: Game::default(),
            review: None,
            report: None,
            flipped: false,
            depth: 10,
            pending_replace: None,
            ui: BoardUi::default(),
        }
    }
}
impl AnalysisWindow {
    fn full_game(&self) -> &Game {
        self.review.as_ref().unwrap_or(&self.game)
    }
    /// True when replacing the board would discard analysis work.
    fn has_content(&self) -> bool {
        self.report.is_some()
            || self.review.is_some()
            || !self.game.moves().is_empty()
            || self.game.initial_fen() != Game::default().fen()
    }
    fn replace_pending(&self) -> bool {
        self.ui.confirmation == Some(Confirmation::ReplaceAnalysis)
    }
    fn invalidate(&mut self) {
        self.ui.invalidate();
        self.pending_replace = None;
    }
    fn search(&mut self, id: window::Id) -> Task<Message> {
        if self.game.is_game_over() {
            self.ui.notice = format!("Game over: {}", self.game.result());
            return Task::none();
        }
        let generation = self.ui.generation;
        let fen = self.game.initial_fen();
        let moves = self.game.uci_moves();
        let depth = self.depth;
        let cancel = Arc::new(AtomicBool::new(false));
        self.ui.busy = true;
        self.ui.notice = "Analyzing position…".into();
        self.ui.search_cancel = Some(Arc::clone(&cancel));
        Task::perform(
            worker(move || engine::analyze_history_with_cancel(fen, moves, depth, cancel)),
            move |result| {
                Message::Window(
                    id,
                    WindowMessage::Engine(generation, result.and_then(std::convert::identity)),
                )
            },
        )
    }
    fn maybe_search(&mut self, id: window::Id) -> Task<Message> {
        if self.game.is_game_over() {
            self.ui.notice = format!("Game over: {}", self.game.result());
            return Task::none();
        }
        self.search(id)
    }
    fn analyze_game(&mut self, id: window::Id) -> Task<Message> {
        if self.ui.busy || self.ui.pending_promotion.is_some() || self.ui.confirmation.is_some() {
            self.ui.notice =
                "Finish the current move or wait for the engine before reviewing the game".into();
            return Task::none();
        }
        let game = self.full_game().clone();
        if game.moves().is_empty() {
            self.ui.notice = "Play or load a game before analyzing it".into();
            return Task::none();
        }
        self.invalidate();
        self.report = None;
        self.ui.busy = true;
        self.ui.notice = "Analyzing every position with Stockfish…".into();
        let generation = self.ui.generation;
        let depth = self.depth;
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicUsize::new(0));
        self.ui.search_cancel = Some(Arc::clone(&cancel));
        self.ui.report_progress = Some(Arc::clone(&progress));
        Task::perform(
            worker(move || report::analyze_game_with_cancel(&game, depth, cancel, progress)),
            move |result| {
                Message::Window(
                    id,
                    WindowMessage::Report(generation, result.and_then(std::convert::identity)),
                )
            },
        )
    }
    /// Move the board cursor to `ply` of the full line.
    fn review_ply(&mut self, ply: usize) -> bool {
        let full_game = self.full_game().clone();
        let Some(position) = full_game.at_ply(ply) else {
            return false;
        };
        let total = full_game.moves().len();
        self.invalidate();
        self.game = position;
        self.review = (ply < total).then_some(full_game);
        self.ui.notice = if ply < total {
            format!("Reviewing move {ply} of {total} — return to the latest move to play")
        } else {
            "Latest position".into()
        };
        true
    }
    fn move_piece(&mut self, id: window::Id, from: Square, to: Square) -> Task<Message> {
        if self.ui.busy
            || self.ui.pending_promotion.is_some()
            || self.ui.confirmation.is_some()
            || self.game.is_game_over()
            || self.review.is_some()
        {
            return Task::none();
        }
        let promotes = self.game.position.piece_on(from) == Some(Role::Pawn)
            && (to.to_string().ends_with('8') || to.to_string().ends_with('1'))
            && self.game.legal_targets(from).contains(&to);
        if promotes {
            self.ui.pending_promotion = Some((from, to));
            self.ui.notice = "Choose a piece for your pawn".into();
            return Task::none();
        }
        self.finish_move(id, from, to, Role::Queen)
    }
    fn finish_move(
        &mut self,
        id: window::Id,
        from: Square,
        to: Square,
        promotion: Role,
    ) -> Task<Message> {
        if self.game.is_game_over() {
            self.ui.notice = format!("Game over: {}", self.game.result());
            return Task::none();
        }
        match self.game.play(from, to, promotion) {
            Ok(()) => {
                self.review = None;
                self.report = None;
                self.invalidate();
                self.ui.notice = format!("{:?} to move", self.game.position.side_to_move());
                self.maybe_search(id)
            }
            Err(_) => {
                self.ui.selected = (self.game.position.color_on(to)
                    == Some(self.game.position.side_to_move()))
                .then_some(to);
                Task::none()
            }
        }
    }
    /// Accept a game copied from a Play window: apply it now, or ask before
    /// discarding existing Analysis work.
    fn receive_copy(&mut self, game: Game, flipped: bool) {
        if self.has_content() || self.replace_pending() {
            self.pending_replace = Some(PendingCopy { game, flipped });
            self.ui.confirmation = Some(Confirmation::ReplaceAnalysis);
            self.ui.notice = "Incoming game from Play — waiting for your decision".into();
        } else {
            self.apply_copy(game, flipped);
        }
    }
    fn apply_copy(&mut self, game: Game, flipped: bool) {
        self.invalidate();
        self.game = game;
        self.review = None;
        self.report = None;
        self.flipped = flipped;
        self.ui.notice = "Game copied from Play — this window is independent from Play".into();
    }
    /// Explicitly load a game (e.g. from History) into this window.
    fn load_game(&mut self, game: Game, notice: &str) {
        self.invalidate();
        self.game = game;
        self.review = None;
        self.report = None;
        self.ui.notice = notice.into();
    }
}

/// Library window: History listing and Settings. It never owns a game, so
/// closing it cannot affect any Play session.
#[derive(Debug)]
struct LibraryWindow {
    tab: LibraryTab,
    pending_resume: Option<usize>,
}
impl Default for LibraryWindow {
    fn default() -> Self {
        Self {
            tab: LibraryTab::History,
            pending_resume: None,
        }
    }
}

/// State owned by one native window. Only the active board window has transient
/// selection/promotion/confirmation and engine-task state.
enum WindowState {
    Stockfish(Box<PlayWindow>),
    Local(Box<PlayWindow>),
    Analysis(Box<AnalysisWindow>),
    Library(LibraryWindow),
}
impl WindowState {
    fn new(kind: WindowKind) -> Self {
        match kind {
            WindowKind::Stockfish => {
                Self::Stockfish(Box::new(PlayWindow::new(WindowKind::Stockfish)))
            }
            WindowKind::Local => Self::Local(Box::new(PlayWindow::new(WindowKind::Local))),
            WindowKind::Analysis => Self::Analysis(Box::default()),
            WindowKind::Library => Self::Library(LibraryWindow::default()),
        }
    }
    fn kind(&self) -> WindowKind {
        match self {
            Self::Stockfish(_) => WindowKind::Stockfish,
            Self::Local(_) => WindowKind::Local,
            Self::Analysis(_) => WindowKind::Analysis,
            Self::Library(_) => WindowKind::Library,
        }
    }
    fn cancel_tasks(&mut self) {
        match self {
            Self::Stockfish(w) | Self::Local(w) => w.ui.cancel_tasks(),
            Self::Analysis(w) => w.ui.cancel_tasks(),
            Self::Library(_) => {}
        }
    }
    /// Short live status appended to the window title, or `None` while idle.
    fn status_title(&self) -> Option<String> {
        match self {
            Self::Stockfish(w) | Self::Local(w) => {
                if w.ui.busy {
                    Some("Thinking…".into())
                } else if let Some(full) = &w.review {
                    Some(format!(
                        "Reviewing {}/{}",
                        w.game.moves().len(),
                        full.moves().len()
                    ))
                } else if w.game.is_game_over() {
                    Some(format!("Game over · {}", w.game.result()))
                } else if w.clock.running_side().is_some() {
                    Some("Clock running".into())
                } else {
                    None
                }
            }
            Self::Analysis(w) => {
                if w.replace_pending() {
                    Some("Incoming game".into())
                } else if let Some(progress) = &w.ui.report_progress {
                    Some(format!(
                        "Reviewing game… {}/{}",
                        progress.load(Ordering::Relaxed),
                        w.full_game().moves().len() + 1
                    ))
                } else if w.ui.busy {
                    Some("Analyzing…".into())
                } else if let Some(full) = &w.review {
                    Some(format!(
                        "Reviewing {}/{}",
                        w.game.moves().len(),
                        full.moves().len()
                    ))
                } else if w.game.is_game_over() {
                    Some(format!("Game over · {}", w.game.result()))
                } else {
                    None
                }
            }
            Self::Library(w) => w.pending_resume.map(|_| "Confirm resume".to_owned()),
        }
    }
    fn update(&mut self, app: &mut App, id: window::Id, message: WindowMessage) -> Task<Message> {
        match self {
            Self::Stockfish(w) | Self::Local(w) => w.update(app, id, message),
            Self::Analysis(w) => w.update(app, id, message),
            Self::Library(w) => w.update(app, id, message),
        }
    }
}

/// Messages addressed to one specific window.
#[derive(Debug, Clone)]
enum WindowMessage {
    // Board interaction.
    Click(Square),
    Drag(Square, Square),
    Promote(Promotion),
    CancelPromotion,
    Panel(PanelTab),
    Review(usize),
    Flip,
    New,
    Reset,
    Undo,
    MoveTextChanged(String),
    SubmitMove,
    FenChanged(String),
    LoadFen,
    CopyFen,
    // Play window controls.
    Player(Player),
    Depth(u32),
    SaveSession,
    CopyToAnalysis,
    RequestResign,
    RequestDraw,
    ClaimRepetition,
    ConfirmResult,
    CancelResult,
    ClockPreset(ClockPreset),
    ClockToggle,
    // Analysis window controls.
    Analyze,
    AnalyzeGame,
    CancelAnalysis,
    ReportMove(usize),
    // Library window controls.
    LibraryTab(LibraryTab),
    RequestResume(usize),
    CancelResume,
    ConfirmResume,
    OpenArchived(usize),
    // Asynchronous results, tagged with the window generation that started them.
    Engine(u64, Result<Analysis, String>),
    Report(u64, Result<GameReport, String>),
    Open,
    Opened(u64, Result<Option<Box<Game>>, String>),
    Save,
    Saved(u64, Result<bool, String>),
}

/// Application-wide messages: window lifecycle, shared preferences and updates.
#[derive(Debug, Clone)]
enum Message {
    /// Open a window of the given kind, or focus it if it is already open.
    OpenWindow(WindowKind),
    /// The close button of a window was pressed (close requests are intercepted).
    WindowCloseRequested(window::Id),
    /// A window was actually closed.
    WindowClosed(window::Id),
    /// Periodic timer for local clocks and game-review progress.
    Tick,
    /// Input or an async result addressed to one window.
    Window(window::Id, WindowMessage),
    BoardTheme(BoardTheme),
    PieceSet(PieceSet),
    Coordinates(bool),
    CheckUpdates,
    UpdateChecked(Result<UpdateStatus, String>),
    OpenRelease,
    BrowserOpened(Result<(), String>),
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

fn window_icon() -> Option<window::Icon> {
    window::icon::from_rgba(
        include_bytes!("../assets/ferrum-icon.rgba").to_vec(),
        64,
        64,
    )
    .ok()
}

fn window_settings(kind: WindowKind) -> window::Settings {
    let (size, min_size) = match kind {
        WindowKind::Library => (Size::new(1000.0, 760.0), Size::new(560.0, 480.0)),
        _ => (Size::new(1200.0, 800.0), Size::new(520.0, 500.0)),
    };
    window::Settings {
        size,
        min_size: Some(min_size),
        icon: window_icon(),
        // Close requests are subscribed to and answered by App::close_window so
        // running engine tasks can be cancelled and the last window can exit.
        exit_on_close_request: false,
        ..window::Settings::default()
    }
}

/// Shared launcher bar shown at the top of every window.
fn nav_bar(current: WindowKind, compact: bool) -> Element<'static, Message> {
    let brand: Element<'static, Message> = if compact {
        iced::widget::space().width(Length::Fill).into()
    } else {
        column![
            text("FERRUM").size(19),
            text("CHESS STUDIO").size(10).color(muted())
        ]
        .width(Length::Fill)
        .into()
    };
    let nav_button = |label: &'static str, kind: WindowKind| {
        button(text(label).size(13))
            .on_press(Message::OpenWindow(kind))
            .style(if current == kind {
                button::primary
            } else {
                button::secondary
            })
            .padding([6, 9])
    };
    row![
        brand,
        nav_button("Play vs Stockfish", WindowKind::Stockfish),
        nav_button("Local game", WindowKind::Local),
        nav_button("Analysis", WindowKind::Analysis),
        nav_button("Library", WindowKind::Library)
    ]
    .spacing(5)
    .align_y(iced::Alignment::Center)
    .into()
}

/// Owns every open window plus application-wide state shared by all windows.
struct App {
    windows: HashMap<window::Id, WindowState>,
    preferences: Preferences,
    settings_error: Option<String>,
    update_checking: bool,
    update_status: Option<Result<UpdateStatus, String>>,
    archive_dir: Option<std::path::PathBuf>,
    archive_entries: Vec<ArchiveEntry>,
    archive_error: Option<String>,
    history_warning: Option<String>,
    session_dir: Option<std::path::PathBuf>,
    session_entries: Vec<SessionEntry>,
    session_warning: Option<String>,
    exit_requested: bool,
}
impl Default for App {
    fn default() -> Self {
        Self {
            windows: HashMap::new(),
            preferences: Preferences::load(),
            settings_error: None,
            update_checking: false,
            update_status: None,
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
            exit_requested: false,
        }
    }
}

impl App {
    /// Starts the daemon with the main "Play vs Stockfish" window.
    fn boot() -> (Self, Task<Message>) {
        let mut app = Self::default();
        let task = app.request_window(WindowKind::Stockfish);
        (app, task)
    }
    fn title(&self, id: window::Id) -> String {
        match self.windows.get(&id) {
            Some(state) => match state.status_title() {
                Some(status) => format!("Ferrum Chess — {} · {status}", state.kind().title()),
                None => format!("Ferrum Chess — {}", state.kind().title()),
            },
            None => "Ferrum Chess".into(),
        }
    }
    fn view(&self, id: window::Id) -> Element<'_, Message> {
        responsive(move |size| self.layout(id, size)).into()
    }
    fn subscription(&self) -> Subscription<Message> {
        let mut subscriptions = vec![
            window::close_requests().map(Message::WindowCloseRequested),
            window::close_events().map(Message::WindowClosed),
        ];
        let needs_tick = self.windows.values().any(|state| match state {
            WindowState::Local(w) => w.clock.running_side().is_some(),
            WindowState::Analysis(w) => w.ui.report_progress.is_some(),
            _ => false,
        });
        if needs_tick {
            subscriptions
                .push(iced::time::every(Duration::from_millis(200)).map(|_| Message::Tick));
        }
        Subscription::batch(subscriptions)
    }

    // ----- window registry and lifecycle -----

    fn window_id(&self, kind: WindowKind) -> Option<window::Id> {
        self.windows
            .iter()
            .find_map(|(id, state)| (state.kind() == kind).then_some(*id))
    }
    /// Return the existing window of `kind` (focusing it) or create its state and
    /// open a new native window. `window::open` allocates the Id immediately, so
    /// state can be inserted and payloads delivered before the OS window exists.
    fn focus_or_open(&mut self, kind: WindowKind) -> (window::Id, Task<Message>) {
        if let Some(id) = self.window_id(kind) {
            return (id, window::gain_focus(id));
        }
        let (id, task) = window::open(window_settings(kind));
        self.windows.insert(id, WindowState::new(kind));
        (id, task.discard())
    }
    fn request_window(&mut self, kind: WindowKind) -> Task<Message> {
        let (_, task) = self.focus_or_open(kind);
        if kind == WindowKind::Library {
            self.reload_library();
        }
        task
    }
    /// Remove a window's state, cancel its running engine task and close the native
    /// window. Closing the last window requests application exit.
    fn close_window(&mut self, id: window::Id) -> Task<Message> {
        let Some(mut state) = self.windows.remove(&id) else {
            return Task::none();
        };
        state.cancel_tasks();
        let mut tasks = vec![window::close(id)];
        if self.windows.is_empty() && !self.exit_requested {
            self.exit_requested = true;
            tasks.push(iced::exit());
        }
        Task::batch(tasks)
    }
    /// Handles the `Closed` event; normally the state is already gone because
    /// `close_window` removed it, but an externally destroyed window is cleaned here.
    fn window_closed(&mut self, id: window::Id) -> Task<Message> {
        if let Some(mut state) = self.windows.remove(&id) {
            state.cancel_tasks();
        }
        if self.windows.is_empty() && !self.exit_requested {
            self.exit_requested = true;
            return iced::exit();
        }
        Task::none()
    }
    // ----- payload delivery between windows -----

    /// Route a Play game into the Analysis window, opening or focusing it. The
    /// Analysis window decides whether the copy needs confirmation.
    fn deliver_copy_to_analysis(&mut self, game: Game, flipped: bool) -> Task<Message> {
        let (target, task) = self.focus_or_open(WindowKind::Analysis);
        self.with_other_window(target, |state| {
            if let WindowState::Analysis(analysis) = state {
                analysis.receive_copy(game, flipped);
            }
        });
        task
    }
    fn deliver_archived_game(&mut self, game: Game) -> Task<Message> {
        let (target, task) = self.focus_or_open(WindowKind::Analysis);
        self.with_other_window(target, |state| {
            if let WindowState::Analysis(analysis) = state {
                analysis.load_game(game, "Archived game loaded for analysis");
            }
        });
        task
    }
    /// Load a saved session into its own Play window (Stockfish or Local), opening
    /// or focusing that window. Other windows are never modified.
    fn deliver_resume(&mut self, session: Session) -> Task<Message> {
        let kind = match session.mode {
            SessionMode::Stockfish => WindowKind::Stockfish,
            SessionMode::Local => WindowKind::Local,
        };
        let (target, task) = self.focus_or_open(kind);
        let search = self
            .with_other_window(target, |state| match state {
                WindowState::Stockfish(w) | WindowState::Local(w) => {
                    w.load_session(session, target)
                }
                _ => Task::none(),
            })
            .unwrap_or_else(Task::none);
        Task::batch([task, search])
    }
    fn with_other_window<R>(
        &mut self,
        id: window::Id,
        f: impl FnOnce(&mut WindowState) -> R,
    ) -> Option<R> {
        let mut state = self.windows.remove(&id)?;
        let result = f(&mut state);
        self.windows.insert(id, state);
        Some(result)
    }

    // ----- history / sessions / preferences -----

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
    /// Refresh the Library lists and dismiss stale resume prompts.
    fn reload_library(&mut self) {
        self.reload_archive();
        self.reload_sessions();
        for state in self.windows.values_mut() {
            if let WindowState::Library(library) = state {
                library.pending_resume = None;
            }
        }
    }
    fn save_preferences(&mut self) {
        self.settings_error = self.preferences.save().err();
    }
    /// Archive a finished Play game once. Uses only that window's state, so two
    /// Play windows never archive each other's games.
    fn archive_if_finished(&mut self, id: window::Id) {
        let Some(state) = self.windows.get_mut(&id) else {
            return;
        };
        let play = match state {
            WindowState::Stockfish(w) | WindowState::Local(w) => w,
            _ => return,
        };
        if play.is_reviewing() {
            return;
        }
        if !play.game.is_game_over() {
            play.last_archived_pgn = None;
            return;
        }
        let pgn = play.game.to_pgn();
        if play.last_archived_pgn.as_deref() == Some(pgn.as_str()) {
            return;
        }
        let Some(dir) = self.archive_dir.clone() else {
            if !cfg!(test) {
                self.archive_error = Some("Game history directory is unavailable".into());
            }
            return;
        };
        match archive::save(&dir, &play.game, play.kind.label()) {
            Ok(()) => {
                play.last_archived_pgn = Some(pgn);
                self.archive_error = None;
            }
            Err(error) => self.archive_error = Some(error),
        }
    }
    /// One timer tick: charge local clocks in every Local window and archive any
    /// game that just ended. Analysis review progress needs no state change.
    fn tick(&mut self) {
        for state in self.windows.values_mut() {
            if let WindowState::Local(w) = state {
                w.sync_clock();
            }
        }
        let ids: Vec<window::Id> = self
            .windows
            .iter()
            .filter_map(|(id, state)| match state {
                WindowState::Stockfish(_) | WindowState::Local(_) => Some(*id),
                _ => None,
            })
            .collect();
        for id in ids {
            self.archive_if_finished(id);
        }
    }

    // ----- MVU update -----

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::OpenWindow(kind) => self.request_window(kind),
            Message::WindowCloseRequested(id) => self.close_window(id),
            Message::WindowClosed(id) => self.window_closed(id),
            Message::Tick => {
                self.tick();
                Task::none()
            }
            Message::Window(id, message) => {
                let Some(mut state) = self.windows.remove(&id) else {
                    // The window was closed while the task was in flight.
                    return Task::none();
                };
                let task = state.update(self, id, message);
                self.windows.insert(id, state);
                if let Some(WindowState::Stockfish(_) | WindowState::Local(_)) =
                    self.windows.get(&id)
                {
                    self.archive_if_finished(id);
                }
                task
            }
            Message::BoardTheme(theme) => {
                self.preferences.board = theme;
                self.save_preferences();
                Task::none()
            }
            Message::PieceSet(set) => {
                self.preferences.pieces = set;
                self.save_preferences();
                Task::none()
            }
            Message::Coordinates(value) => {
                self.preferences.coordinates = value;
                self.save_preferences();
                Task::none()
            }
            Message::CheckUpdates => {
                if self.update_checking {
                    return Task::none();
                }
                self.update_checking = true;
                self.update_status = None;
                Task::perform(worker(updates::check), |result| {
                    Message::UpdateChecked(result.and_then(std::convert::identity))
                })
            }
            Message::UpdateChecked(result) => {
                self.update_checking = false;
                self.update_status = Some(result);
                Task::none()
            }
            Message::OpenRelease => {
                if matches!(self.update_status, Some(Ok(UpdateStatus::Available(_)))) {
                    return Task::perform(worker(updates::open_release), |result| {
                        Message::BrowserOpened(result.and_then(std::convert::identity))
                    });
                }
                Task::none()
            }
            Message::BrowserOpened(result) => {
                if let Err(error) = result {
                    self.update_status = Some(Err(error));
                }
                Task::none()
            }
        }
    }

    // ----- layout -----

    fn layout(&self, id: window::Id, size: Size) -> Element<'_, Message> {
        match self.windows.get(&id) {
            Some(WindowState::Stockfish(w)) | Some(WindowState::Local(w)) => {
                self.play_layout(id, w, size)
            }
            Some(WindowState::Analysis(w)) => self.analysis_layout(id, w, size),
            Some(WindowState::Library(w)) => self.library_layout(id, w, size),
            None => container(text("This window is closing.").size(16))
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .into(),
        }
    }

    fn play_layout<'a>(
        &'a self,
        id: window::Id,
        w: &'a PlayWindow,
        size: Size,
    ) -> Element<'a, Message> {
        let msg = move |m: WindowMessage| Message::Window(id, m);
        let compact = size.width < 900.0 || size.height < 700.0;
        let board_size = if compact {
            (size.width - 48.0).min((size.height - 150.0).max(220.0))
        } else {
            (size.width - 430.0).min(size.height - 180.0)
        }
        .max(80.0);
        let is_local = w.is_local();
        let header = nav_bar(w.kind, compact);

        let board = Canvas::new(Board::new(id, &w.game, &w.ui, w.flipped, &self.preferences))
            .width(board_size)
            .height(board_size);
        let board: Element<'_, Message> = if w.ui.pending_promotion.is_some() {
            let side = w.game.position.side_to_move();
            let choice = move |label, kind: Promotion| {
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
                .on_press(msg(WindowMessage::Promote(kind)))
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
                        .on_press(msg(WindowMessage::CancelPromotion))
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
        let top_side = if w.flipped { Side::White } else { Side::Black };
        let bottom_side = !top_side;
        let side_label = |side: Side| -> &'static str {
            if is_local {
                "Local player"
            } else if w.player.side() == side {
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
                text(if is_local && w.clock.enabled() {
                    w.clock.formatted(side)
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

        let current_ply = w.game.moves().len();
        let moves = w.full_game().numbered_moves();
        let total_moves = moves.len();
        let status = if w.ui.busy {
            "ENGINE THINKING"
        } else if w.review.is_some() {
            "REVIEW"
        } else if w.game.is_game_over() {
            "GAME OVER"
        } else {
            "READY"
        };
        let heading = if is_local {
            "Local game"
        } else {
            "Play Stockfish"
        };
        let tab = move |label: &'static str, value| {
            button(text(label).size(13))
                .on_press(msg(WindowMessage::Panel(value)))
                .style(if w.ui.panel_tab == value {
                    button::primary
                } else {
                    button::secondary
                })
                .padding([7, 9])
        };
        let tabs = row![
            tab("Moves", PanelTab::Moves),
            tab("Game", PanelTab::Actions),
            tab("Position", PanelTab::Position)
        ]
        .spacing(5);
        let status_card = container(
            column![
                text(status).size(11).color(accent()),
                text(&w.ui.notice).size(13)
            ]
            .spacing(5),
        )
        .padding(10)
        .width(Length::Fill)
        .style(card_style);
        let body: Element<'_, Message> = match w.ui.panel_tab {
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
                            .on_press(msg(WindowMessage::Review(i + 1)))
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
                column![
                    row![
                        button("New").on_press(msg(WindowMessage::New)),
                        button("Undo")
                            .on_press(msg(WindowMessage::Undo))
                            .style(button::secondary),
                        button("Flip")
                            .on_press(msg(WindowMessage::Flip))
                            .style(button::secondary)
                    ]
                    .spacing(6),
                    row![
                        button("|<")
                            .on_press(msg(WindowMessage::Review(0)))
                            .style(button::secondary),
                        button("<")
                            .on_press(msg(WindowMessage::Review(current_ply.saturating_sub(1))))
                            .style(button::secondary),
                        button(">")
                            .on_press(msg(WindowMessage::Review(
                                (current_ply + 1).min(total_moves)
                            )))
                            .style(button::secondary),
                        button(">|")
                            .on_press(msg(WindowMessage::Review(total_moves)))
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
                    row![
                        button("Copy game to Analysis")
                            .on_press(msg(WindowMessage::CopyToAnalysis))
                            .style(button::secondary),
                        button("Save progress")
                            .on_press(msg(WindowMessage::SaveSession))
                            .style(button::secondary)
                    ]
                    .spacing(6),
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
                let confirmation =
                    w.ui.confirmation
                        .filter(|c| !matches!(c, Confirmation::ReplaceAnalysis));
                let result_controls: Element<'_, Message> = if let Some(confirmation) = confirmation
                {
                    let label = match confirmation {
                        Confirmation::Resign(side) => format!("Confirm {side:?} resigns?"),
                        Confirmation::AgreeDraw => "Confirm both players agree to a draw?".into(),
                        Confirmation::ReplaceAnalysis => unreachable!(),
                    };
                    column![
                        text(label).size(13),
                        row![
                            button("Confirm").on_press(msg(WindowMessage::ConfirmResult)),
                            button("Cancel")
                                .on_press(msg(WindowMessage::CancelResult))
                                .style(button::secondary)
                        ]
                        .spacing(6)
                    ]
                    .spacing(6)
                    .into()
                } else if w.review.is_some() {
                    text("Return to the latest move to play.")
                        .size(12)
                        .color(muted())
                        .into()
                } else {
                    let mut controls = iced::widget::Column::new().spacing(6);
                    if !w.game.is_game_over() {
                        controls = controls.push(
                            button("Resign")
                                .on_press(msg(WindowMessage::RequestResign))
                                .style(button::secondary),
                        );
                    }
                    if is_local && !w.game.is_game_over() {
                        controls = controls.push(
                            button("Agree draw")
                                .on_press(msg(WindowMessage::RequestDraw))
                                .style(button::secondary),
                        );
                    }
                    if w.game.can_claim_repetition() {
                        controls = controls.push(
                            button("Claim threefold draw")
                                .on_press(msg(WindowMessage::ClaimRepetition))
                                .style(button::secondary),
                        );
                    }
                    controls.into()
                };
                let clock_or_engine: Element<'_, Message> = if is_local {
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
                                Some(w.clock.preset()),
                                move |preset| msg(WindowMessage::ClockPreset(preset))
                            )
                            .width(Length::Fill),
                            button(if w.clock.running_side().is_some() {
                                "Pause"
                            } else {
                                "Start"
                            })
                            .on_press(msg(WindowMessage::ClockToggle))
                            .style(button::secondary)
                        ]
                        .spacing(6),
                        text("Changing the preset or undoing resets both clocks.")
                            .size(11)
                            .color(muted())
                    ]
                    .spacing(6)
                    .into()
                } else {
                    let mut section = iced::widget::Column::new().spacing(6);
                    section = section.push(text("PLAY AS").size(11).color(muted()));
                    if w.is_unstarted() {
                        section = section.push(
                            pick_list(
                                [Player::White, Player::Black],
                                Some(w.player),
                                move |player| msg(WindowMessage::Player(player)),
                            )
                            .width(Length::Fill),
                        );
                    } else {
                        section = section.push(
                            text(format!("You play {} · press New to change sides", w.player))
                                .size(12),
                        );
                    }
                    section = section
                        .push(text("ENGINE DEPTH").size(11).color(muted()))
                        .push(
                            pick_list(DEPTH_OPTIONS, Some(w.depth), move |depth| {
                                msg(WindowMessage::Depth(depth))
                            })
                            .width(Length::Fill),
                        );
                    section.into()
                };
                column![clock_or_engine, result_controls].spacing(10).into()
            }
            PanelTab::Position => column![
                text("ENTER A MOVE").size(11).color(muted()),
                row![
                    text_input("e2e4", &w.ui.move_input)
                        .on_input(move |value| msg(WindowMessage::MoveTextChanged(value)))
                        .on_submit(msg(WindowMessage::SubmitMove))
                        .width(Length::Fill),
                    button("Move")
                        .on_press(msg(WindowMessage::SubmitMove))
                        .style(button::secondary)
                ]
                .spacing(6),
                text("POSITION FEN").size(11).color(muted()),
                text_input("Paste FEN", &w.ui.fen_input)
                    .on_input(move |value| msg(WindowMessage::FenChanged(value)))
                    .on_submit(msg(WindowMessage::LoadFen)),
                row![
                    button("Load FEN")
                        .on_press(msg(WindowMessage::LoadFen))
                        .style(button::secondary),
                    button("Copy FEN")
                        .on_press(msg(WindowMessage::CopyFen))
                        .style(button::secondary)
                ]
                .spacing(6),
                row![
                    button("Open PGN")
                        .on_press(msg(WindowMessage::Open))
                        .style(button::secondary),
                    button("Save PGN")
                        .on_press(msg(WindowMessage::Save))
                        .style(button::secondary)
                ]
                .spacing(6),
                button("Restart position")
                    .on_press(msg(WindowMessage::Reset))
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

    fn analysis_layout<'a>(
        &'a self,
        id: window::Id,
        w: &'a AnalysisWindow,
        size: Size,
    ) -> Element<'a, Message> {
        let msg = move |m: WindowMessage| Message::Window(id, m);
        let compact = size.width < 900.0 || size.height < 700.0;
        let board_size = if compact {
            (size.width - 48.0).min((size.height - 150.0).max(220.0))
        } else {
            (size.width - 430.0).min(size.height - 180.0)
        }
        .max(80.0);
        let header = nav_bar(WindowKind::Analysis, compact);

        let board = Canvas::new(Board::new(id, &w.game, &w.ui, w.flipped, &self.preferences))
            .width(board_size)
            .height(board_size);
        let board: Element<'_, Message> = if w.ui.pending_promotion.is_some() {
            let side = w.game.position.side_to_move();
            let choice = move |label, kind: Promotion| {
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
                .on_press(msg(WindowMessage::Promote(kind)))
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
                        .on_press(msg(WindowMessage::CancelPromotion))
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
        let top_side = if w.flipped { Side::White } else { Side::Black };
        let bottom_side = !top_side;
        let player_row = |side: Side| {
            row![
                text(format!("{side:?}")).size(16),
                text("  •  ").color(muted()),
                text("Analysis").size(13).color(muted()),
                iced::widget::space().width(Length::Fill),
            ]
            .width(Length::Fill)
            .align_y(iced::Alignment::Center)
        };
        let board_area = column![player_row(top_side), board, player_row(bottom_side)]
            .spacing(8)
            .width(board_size);

        let current_ply = w.game.moves().len();
        let moves = w.full_game().numbered_moves();
        let total_moves = moves.len();
        let status = if w.ui.busy {
            "ENGINE THINKING"
        } else if w.review.is_some() {
            "REVIEW"
        } else if w.game.is_game_over() {
            "GAME OVER"
        } else {
            "READY"
        };
        let tab = move |label: &'static str, value| {
            button(text(label).size(13))
                .on_press(msg(WindowMessage::Panel(value)))
                .style(if w.ui.panel_tab == value {
                    button::primary
                } else {
                    button::secondary
                })
                .padding([7, 9])
        };
        let tabs = row![
            tab("Moves", PanelTab::Moves),
            tab("Review", PanelTab::Actions),
            tab("Position", PanelTab::Position)
        ]
        .spacing(5);
        let status_card = container(
            column![
                text(status).size(11).color(accent()),
                text(&w.ui.notice).size(13)
            ]
            .spacing(5),
        )
        .padding(10)
        .width(Length::Fill)
        .style(card_style);
        let replace_prompt: Element<'_, Message> = if w.replace_pending() {
            container(
                column![
                    text("Replace the Analysis board with the incoming game?").size(13),
                    text("The current Analysis line and game review will be discarded.")
                        .size(11)
                        .color(muted()),
                    row![
                        button("Replace").on_press(msg(WindowMessage::ConfirmResult)),
                        button("Cancel")
                            .on_press(msg(WindowMessage::CancelResult))
                            .style(button::secondary)
                    ]
                    .spacing(6)
                ]
                .spacing(6),
            )
            .padding(10)
            .width(Length::Fill)
            .style(card_style)
            .into()
        } else {
            iced::widget::space().height(0).into()
        };
        let body: Element<'_, Message> = match w.ui.panel_tab {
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
                            .on_press(msg(WindowMessage::Review(i + 1)))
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
                column![
                    row![
                        button("New").on_press(msg(WindowMessage::New)),
                        button("Undo")
                            .on_press(msg(WindowMessage::Undo))
                            .style(button::secondary),
                        button("Flip")
                            .on_press(msg(WindowMessage::Flip))
                            .style(button::secondary)
                    ]
                    .spacing(6),
                    row![
                        button("|<")
                            .on_press(msg(WindowMessage::Review(0)))
                            .style(button::secondary),
                        button("<")
                            .on_press(msg(WindowMessage::Review(current_ply.saturating_sub(1))))
                            .style(button::secondary),
                        button(">")
                            .on_press(msg(WindowMessage::Review(
                                (current_ply + 1).min(total_moves)
                            )))
                            .style(button::secondary),
                        button(">|")
                            .on_press(msg(WindowMessage::Review(total_moves)))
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
                    button("Analyze position")
                        .on_press(msg(WindowMessage::Analyze))
                        .style(button::secondary),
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
                let review_control: Element<'_, Message> =
                    if let Some(progress) = &w.ui.report_progress {
                        column![
                            text(format!(
                                "Reviewing positions: {} / {}",
                                progress.load(Ordering::Relaxed),
                                total_moves + 1
                            ))
                            .size(12),
                            button("Cancel game review")
                                .on_press(msg(WindowMessage::CancelAnalysis))
                                .style(button::secondary)
                        ]
                        .spacing(6)
                        .into()
                    } else {
                        button("Analyze entire game")
                            .on_press(msg(WindowMessage::AnalyzeGame))
                            .style(button::secondary)
                            .into()
                    };
                let details: Element<'_, Message> = if let Some(report) = &w.report {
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
                        .on_press(msg(WindowMessage::ReportMove(index)))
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
                    pick_list(DEPTH_OPTIONS, Some(w.depth), move |depth| {
                        msg(WindowMessage::Depth(depth))
                    })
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
            PanelTab::Position => column![
                text("ENTER A MOVE").size(11).color(muted()),
                row![
                    text_input("e2e4", &w.ui.move_input)
                        .on_input(move |value| msg(WindowMessage::MoveTextChanged(value)))
                        .on_submit(msg(WindowMessage::SubmitMove))
                        .width(Length::Fill),
                    button("Move")
                        .on_press(msg(WindowMessage::SubmitMove))
                        .style(button::secondary)
                ]
                .spacing(6),
                text("POSITION FEN").size(11).color(muted()),
                text_input("Paste FEN", &w.ui.fen_input)
                    .on_input(move |value| msg(WindowMessage::FenChanged(value)))
                    .on_submit(msg(WindowMessage::LoadFen)),
                row![
                    button("Load FEN")
                        .on_press(msg(WindowMessage::LoadFen))
                        .style(button::secondary),
                    button("Copy FEN")
                        .on_press(msg(WindowMessage::CopyFen))
                        .style(button::secondary)
                ]
                .spacing(6),
                row![
                    button("Open PGN")
                        .on_press(msg(WindowMessage::Open))
                        .style(button::secondary),
                    button("Save PGN")
                        .on_press(msg(WindowMessage::Save))
                        .style(button::secondary)
                ]
                .spacing(6),
                button("Restart position")
                    .on_press(msg(WindowMessage::Reset))
                    .style(button::text),
            ]
            .spacing(10)
            .into(),
        };
        let panel = column![
            text("Analysis board").size(23),
            status_card,
            replace_prompt,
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

    fn library_layout<'a>(
        &'a self,
        id: window::Id,
        w: &'a LibraryWindow,
        size: Size,
    ) -> Element<'a, Message> {
        let msg = move |m: WindowMessage| Message::Window(id, m);
        let compact = size.width < 900.0 || size.height < 700.0;
        let header = nav_bar(WindowKind::Library, compact);
        let tab = move |label: &'static str, value: LibraryTab| {
            button(text(label).size(14))
                .on_press(msg(WindowMessage::LibraryTab(value)))
                .style(if w.tab == value {
                    button::primary
                } else {
                    button::secondary
                })
                .padding([7, 11])
        };
        let tabs = row![
            tab("History", LibraryTab::History),
            tab("Settings", LibraryTab::Settings)
        ]
        .spacing(6);
        let body: Element<'_, Message> = match w.tab {
            LibraryTab::History => self.library_history(id, w),
            LibraryTab::Settings => self.library_settings(size, compact),
        };
        container(
            column![
                header,
                text("Library").size(28),
                tabs,
                container(body).width(Length::Fill).height(Length::Fill)
            ]
            .spacing(14)
            .padding(20),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn library_history<'a>(&'a self, id: window::Id, w: &'a LibraryWindow) -> Element<'a, Message> {
        let msg = move |m: WindowMessage| Message::Window(id, m);
        let mut entries = iced::widget::Column::new()
            .spacing(8)
            .push(text("Saved sessions").size(19));
        if self.session_entries.is_empty() {
            entries = entries.push(
                text("No saved unfinished games. Use Save progress in a Play window.")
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
                                text(format!(
                                    "Saved {}",
                                    archive::display_date(entry.timestamp_ms)
                                ))
                                .size(12)
                                .color(muted()),
                            ]
                            .spacing(5)
                            .width(Length::Fill),
                            text("Resume  →").size(13).color(accent())
                        ]
                        .align_y(iced::Alignment::Center),
                    )
                    .on_press(msg(WindowMessage::RequestResume(index)))
                    .style(list_row_style)
                    .padding([12, 16])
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
                                text(format!("Game {}  ·  {}", i + 1, entry.result)).size(16),
                                text(format!(
                                    "{}  ·  {} plies  ·  {}",
                                    entry.mode,
                                    entry.plies,
                                    archive::display_date(entry.timestamp_ms)
                                ))
                                .size(12)
                                .color(muted()),
                            ]
                            .spacing(5)
                            .width(Length::Fill),
                            text("Open in analysis  →").size(13).color(accent())
                        ]
                        .align_y(iced::Alignment::Center),
                    )
                    .on_press(msg(WindowMessage::OpenArchived(i)))
                    .style(list_row_style)
                    .padding([12, 16])
                    .width(Length::Fill),
                );
            }
        }
        let confirm: Element<'_, Message> = if let Some(index) = w.pending_resume {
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
                    text("Only the {target} window is changed. Clock times are not restored.")
                        .size(12)
                        .color(muted()),
                    row![
                        button("Resume game").on_press(msg(WindowMessage::ConfirmResume)),
                        button("Cancel")
                            .on_press(msg(WindowMessage::CancelResume))
                            .style(button::secondary)
                    ]
                    .spacing(6)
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
        column![
            text("Saved sessions and completed games are stored on this device.")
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
        .height(Length::Fill)
        .into()
    }

    fn library_settings(&self, size: Size, compact: bool) -> Element<'_, Message> {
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
            text("Preview · starting position · applies to every window")
                .size(12)
                .color(muted()),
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
                    .unwrap_or("Settings are stored on this device and shared by all windows.")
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
        scrollable(column![cards, text("").size(1)].spacing(0))
            .height(Length::Fill)
            .into()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        for state in self.windows.values_mut() {
            state.cancel_tasks();
        }
    }
}
impl PlayWindow {
    fn update(&mut self, app: &mut App, id: window::Id, message: WindowMessage) -> Task<Message> {
        match message {
            WindowMessage::Click(square) => {
                if self.ui.busy
                    || !self.clock_allows_move()
                    || self.ui.pending_promotion.is_some()
                    || self.ui.confirmation.is_some()
                    || self.game.is_game_over()
                    || self.review.is_some()
                    || (self.is_stockfish()
                        && self.game.position.side_to_move() != self.player.side())
                {
                    return Task::none();
                }
                if let Some(from) = self.ui.selected.filter(|from| *from != square) {
                    return self.move_piece(id, from, square);
                }
                self.ui.selected = (self.game.position.color_on(square)
                    == Some(self.game.position.side_to_move()))
                .then_some(square);
            }
            WindowMessage::Drag(from, to) => return self.move_piece(id, from, to),
            WindowMessage::Promote(promotion) => {
                if let Some((from, to)) = self.ui.pending_promotion.take() {
                    return self.finish_move(id, from, to, promotion.role());
                }
            }
            WindowMessage::CancelPromotion => {
                self.ui.pending_promotion = None;
                self.ui.selected = None;
                self.ui.notice = "Promotion cancelled".into();
            }
            WindowMessage::Panel(tab) => self.ui.panel_tab = tab,
            WindowMessage::Player(player) => {
                if !self.is_stockfish() || self.player == player {
                    // Re-selecting the current side is not a request to reset the game.
                    return Task::none();
                }
                if !self.is_unstarted() {
                    self.ui.notice = "Start a new game before changing sides".into();
                    return Task::none();
                }
                self.ui.invalidate();
                self.player = player;
                self.flipped = player == Player::Black;
                self.game = Game::default();
                self.review = None;
                self.clock.reset();
                self.last_archived_pgn = None;
                self.ui.notice = format!("New game — you play {player}");
                return self.maybe_search(id);
            }
            WindowMessage::Depth(depth) => {
                if !(1..=32).contains(&depth) || self.depth == depth {
                    return Task::none();
                }
                self.depth = depth;
                // Restart a running search at the new depth; keep interaction state.
                self.ui.cancel_tasks();
                return self.maybe_search(id);
            }
            WindowMessage::CopyToAnalysis => {
                if self.ui.pending_promotion.is_some() || self.ui.confirmation.is_some() {
                    self.ui.notice = "Finish the current prompt before copying to Analysis".into();
                    return Task::none();
                }
                let game = self.full_game().clone();
                let flipped = self.flipped;
                self.ui.notice = "Game sent to the Analysis window".into();
                return app.deliver_copy_to_analysis(game, flipped);
            }
            WindowMessage::SaveSession => {
                let session = Session {
                    game: self.full_game().clone(),
                    mode: if self.is_local() {
                        SessionMode::Local
                    } else {
                        SessionMode::Stockfish
                    },
                    player: if self.is_local() {
                        Side::White
                    } else {
                        self.player.side()
                    },
                    flipped: self.flipped,
                    depth: self.depth,
                };
                let result = app
                    .session_dir
                    .as_ref()
                    .ok_or_else(|| "Session directory is unavailable".to_owned())
                    .and_then(|dir| session::save(dir, &session));
                match result {
                    Ok(()) => {
                        app.session_warning = None;
                        self.ui.notice =
                            "Progress saved locally. Clock times are not saved.".into();
                    }
                    Err(error) => {
                        app.session_warning = Some(error.clone());
                        self.ui.notice = error;
                    }
                }
            }
            WindowMessage::MoveTextChanged(value) => self.ui.move_input = value,
            WindowMessage::SubmitMove => {
                if self.ui.busy
                    || !self.clock_allows_move()
                    || self.ui.pending_promotion.is_some()
                    || self.ui.confirmation.is_some()
                    || self.review.is_some()
                    || self.game.is_game_over()
                    || (self.is_stockfish()
                        && self.game.position.side_to_move() != self.player.side())
                {
                    self.ui.notice = "Cannot move right now".into();
                    return Task::none();
                }
                let input = self.ui.move_input.trim().to_ascii_lowercase();
                if !input.is_ascii() || !(input.len() == 4 || input.len() == 5) {
                    self.ui.notice = "Enter a move like e2e4 or e7e8q".into();
                    return Task::none();
                }
                let from = input.get(..2).and_then(|v| v.parse::<Square>().ok());
                let to = input.get(2..4).and_then(|v| v.parse::<Square>().ok());
                if let (Some(from), Some(to)) = (from, to) {
                    if input.len() == 4 && self.game.legal_targets(from).contains(&to) {
                        self.ui.move_input.clear();
                        return self.move_piece(id, from, to);
                    }
                    if input.len() == 5 {
                        let was_over = self.game.is_game_over();
                        self.sync_clock();
                        if !was_over && self.game.is_game_over() {
                            return Task::none();
                        }
                        if self.game.is_game_over() || !self.clock_allows_move() {
                            self.ui.notice = "Start the clock before moving".into();
                            return Task::none();
                        }
                        let moved = self.game.position.side_to_move();
                        match self.game.play_uci(&input) {
                            Ok(()) => {
                                self.clock_after_move(moved);
                                self.ui.move_input.clear();
                                self.review = None;
                                self.ui.invalidate();
                                self.ui.notice =
                                    format!("{:?} to move", self.game.position.side_to_move());
                                return self.maybe_search(id);
                            }
                            Err(error) => self.ui.notice = error,
                        }
                    } else {
                        self.ui.notice = "Illegal move".into();
                    }
                } else {
                    self.ui.notice = "Enter a move like e2e4 or e7e8q".into();
                }
            }
            WindowMessage::FenChanged(value) => self.ui.fen_input = value,
            WindowMessage::LoadFen => match Game::from_fen(&self.ui.fen_input) {
                Ok(game) => {
                    self.ui.invalidate();
                    self.clock.reset();
                    self.game = game;
                    self.review = None;
                    self.last_archived_pgn = None;
                    self.ui.notice = "FEN loaded as a new game".into();
                    return self.maybe_search(id);
                }
                Err(error) => self.ui.notice = error,
            },
            WindowMessage::CopyFen => {
                self.ui.notice = "Position FEN copied".into();
                return iced::clipboard::write(self.game.fen());
            }
            WindowMessage::RequestResign | WindowMessage::RequestDraw => {
                if self.ui.busy
                    || self.ui.pending_promotion.is_some()
                    || self.ui.confirmation.is_some()
                    || self.review.is_some()
                    || self.game.is_game_over()
                {
                    self.ui.notice = "Cannot end the game right now".into();
                } else if matches!(message, WindowMessage::RequestDraw) {
                    if self.is_local() {
                        self.ui.confirmation = Some(Confirmation::AgreeDraw);
                    }
                } else {
                    let side = if self.is_stockfish() {
                        self.player.side()
                    } else {
                        self.game.position.side_to_move()
                    };
                    self.ui.confirmation = Some(Confirmation::Resign(side));
                }
            }
            WindowMessage::CancelResult => self.ui.confirmation = None,
            WindowMessage::ConfirmResult => {
                let Some(action) = self.ui.confirmation.take() else {
                    return Task::none();
                };
                let result = match action {
                    Confirmation::Resign(side) => self.game.resign(side),
                    Confirmation::AgreeDraw => self.game.agree_draw(),
                    Confirmation::ReplaceAnalysis => return Task::none(),
                };
                match result {
                    Ok(()) => {
                        self.clock.pause();
                        self.ui.invalidate();
                        self.ui.notice = format!("Game over: {}", self.game.result());
                    }
                    Err(error) => self.ui.notice = error,
                }
            }
            WindowMessage::ClaimRepetition => {
                if self.ui.busy
                    || self.ui.pending_promotion.is_some()
                    || self.ui.confirmation.is_some()
                    || self.review.is_some()
                {
                    self.ui.notice = "Cannot claim a draw right now".into();
                } else {
                    match self.game.claim_repetition() {
                        Ok(()) => {
                            self.clock.pause();
                            self.ui.invalidate();
                            self.ui.notice = "Draw claimed by threefold repetition".into();
                        }
                        Err(error) => self.ui.notice = error,
                    }
                }
            }
            WindowMessage::ClockPreset(preset) => {
                if self.is_local() {
                    self.clock = Clock::new(preset);
                    self.ui.notice = "Clock reset; press Start clock to play".into();
                }
            }
            WindowMessage::ClockToggle => {
                if self.is_local() {
                    if self.clock.running_side().is_some() {
                        self.clock.pause();
                        self.ui.notice = "Clock paused".into();
                    } else if self.review.is_none()
                        && !self.game.is_game_over()
                        && !self.ui.busy
                        && self
                            .clock
                            .start(self.game.position.side_to_move(), Instant::now())
                    {
                        self.ui.notice = "Clock running".into();
                    }
                }
            }
            WindowMessage::Review(ply) => {
                if self.review_ply(ply) && self.review.is_none() {
                    return self.maybe_search(id);
                }
            }
            WindowMessage::Flip => self.flipped = !self.flipped,
            WindowMessage::New => {
                self.ui.invalidate();
                self.game = Game::default();
                self.review = None;
                self.clock.reset();
                self.last_archived_pgn = None;
                self.ui.notice = "New game".into();
                return self.maybe_search(id);
            }
            WindowMessage::Reset => {
                self.ui.invalidate();
                self.game.reset();
                self.review = None;
                self.clock.reset();
                self.last_archived_pgn = None;
                self.ui.notice = "Position restarted".into();
                return self.maybe_search(id);
            }
            WindowMessage::Undo => {
                if self.review.is_some() {
                    let target = self.game.moves().len().saturating_sub(1);
                    if self.review_ply(target) && self.review.is_none() {
                        return self.maybe_search(id);
                    }
                    return Task::none();
                }
                self.ui.invalidate();
                let had_adjudication = self.game.has_adjudication();
                self.clock.reset();
                self.last_archived_pgn = None;
                if self.game.undo()
                    && !had_adjudication
                    && self.is_stockfish()
                    && self.game.position.side_to_move() != self.player.side()
                {
                    self.game.undo();
                }
                self.ui.notice = "Move undone".into();
                return self.maybe_search(id);
            }
            WindowMessage::Engine(generation, result) => {
                if generation != self.ui.generation {
                    return Task::none();
                }
                self.ui.busy = false;
                self.ui.search_cancel = None;
                match result {
                    Ok(analysis) => {
                        self.ui.notice = format!(
                            "Evaluation (White): {} · depth {} · best {}",
                            analysis.score, analysis.depth, analysis.best_move
                        );
                        if self.is_stockfish()
                            && self.review.is_none()
                            && self.game.position.side_to_move() != self.player.side()
                        {
                            self.ui.hint = None;
                            if let Err(error) = self.game.play_uci(&analysis.best_move) {
                                self.ui.notice = error;
                            } else if self.game.is_game_over() {
                                self.ui.notice = format!("Game over: {}", self.game.result());
                            }
                        } else {
                            self.ui.hint = Some(analysis);
                        }
                    }
                    Err(error) => self.ui.notice = error,
                }
            }
            WindowMessage::Open => {
                let generation = self.ui.generation;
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
                    move |result| {
                        Message::Window(
                            id,
                            WindowMessage::Opened(
                                generation,
                                result.and_then(std::convert::identity),
                            ),
                        )
                    },
                );
            }
            WindowMessage::Opened(generation, result) => {
                if generation != self.ui.generation {
                    if matches!(result, Ok(Some(_))) {
                        self.ui.notice =
                            "Position changed while the dialog was open; PGN not loaded".into();
                    }
                    return Task::none();
                }
                match result {
                    Ok(Some(game)) => {
                        self.ui.invalidate();
                        self.clock.reset();
                        self.game = *game;
                        self.review = None;
                        self.last_archived_pgn = None;
                        self.ui.notice = "PGN loaded".into();
                        return self.maybe_search(id);
                    }
                    Ok(None) => {}
                    Err(error) => self.ui.notice = format!("Cannot open PGN: {error}"),
                }
            }
            WindowMessage::Save => {
                let pgn = self.full_game().to_pgn();
                let generation = self.ui.generation;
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
                    move |result| {
                        Message::Window(
                            id,
                            WindowMessage::Saved(
                                generation,
                                result.and_then(std::convert::identity),
                            ),
                        )
                    },
                );
            }
            WindowMessage::Saved(generation, result) => {
                if generation != self.ui.generation {
                    return Task::none();
                }
                match result {
                    Ok(true) => self.ui.notice = "PGN saved".into(),
                    Ok(false) => {}
                    Err(error) => self.ui.notice = format!("Cannot save PGN: {error}"),
                }
            }
            _ => {}
        }
        Task::none()
    }
}

impl AnalysisWindow {
    fn update(&mut self, _app: &mut App, id: window::Id, message: WindowMessage) -> Task<Message> {
        // A pending incoming game is a prompt like any other: the board waits
        // for Replace or Cancel before anything can change the line.
        if self.replace_pending()
            && !matches!(
                message,
                WindowMessage::ConfirmResult
                    | WindowMessage::CancelResult
                    | WindowMessage::Panel(_)
                    | WindowMessage::Flip
                    | WindowMessage::MoveTextChanged(_)
                    | WindowMessage::FenChanged(_)
                    | WindowMessage::CopyFen
            )
        {
            self.ui.notice = "Confirm or cancel the incoming game first".into();
            return Task::none();
        }
        match message {
            WindowMessage::Click(square) => {
                if self.ui.busy
                    || self.ui.pending_promotion.is_some()
                    || self.ui.confirmation.is_some()
                    || self.game.is_game_over()
                    || self.review.is_some()
                {
                    return Task::none();
                }
                if let Some(from) = self.ui.selected.filter(|from| *from != square) {
                    return self.move_piece(id, from, square);
                }
                self.ui.selected = (self.game.position.color_on(square)
                    == Some(self.game.position.side_to_move()))
                .then_some(square);
            }
            WindowMessage::Drag(from, to) => return self.move_piece(id, from, to),
            WindowMessage::Promote(promotion) => {
                if let Some((from, to)) = self.ui.pending_promotion.take() {
                    return self.finish_move(id, from, to, promotion.role());
                }
            }
            WindowMessage::CancelPromotion => {
                self.ui.pending_promotion = None;
                self.ui.selected = None;
                self.ui.notice = "Promotion cancelled".into();
            }
            WindowMessage::Panel(tab) => self.ui.panel_tab = tab,
            WindowMessage::Flip => self.flipped = !self.flipped,
            WindowMessage::Depth(depth) => {
                if !(1..=32).contains(&depth) || self.depth == depth {
                    return Task::none();
                }
                self.depth = depth;
                // A review computed at another depth no longer describes this window.
                self.report = None;
                self.ui.cancel_tasks();
                return self.maybe_search(id);
            }
            WindowMessage::Analyze => {
                self.ui.invalidate();
                return self.search(id);
            }
            WindowMessage::AnalyzeGame => return self.analyze_game(id),
            WindowMessage::CancelAnalysis => {
                self.ui.invalidate();
                self.ui.notice = "Analysis cancelled".into();
            }
            WindowMessage::ReportMove(index) => {
                let Some(entry) = self
                    .report
                    .as_ref()
                    .and_then(|report| report.moves.get(index))
                    .cloned()
                else {
                    return Task::none();
                };
                if index > self.full_game().moves().len() {
                    // Defensive: a review that does not fit the line on the board is stale.
                    self.report = None;
                    self.ui.notice =
                        "Game review no longer matches the board; run Analyze entire game again"
                            .into();
                    return Task::none();
                }
                if !self.review_ply(index) {
                    return Task::none();
                }
                self.ui.hint = Some(entry.before);
                self.ui.notice = format!(
                    "{}: {}. Best move shown on the board.",
                    entry.label, entry.classification
                );
            }
            WindowMessage::Review(ply) => {
                if self.review_ply(ply) && self.review.is_none() {
                    return self.maybe_search(id);
                }
            }
            WindowMessage::New => {
                self.invalidate();
                self.game = Game::default();
                self.review = None;
                self.report = None;
                self.ui.notice = "New game".into();
                return self.maybe_search(id);
            }
            WindowMessage::Reset => {
                self.invalidate();
                self.game.reset();
                self.review = None;
                self.report = None;
                self.ui.notice = "Position restarted".into();
                return self.maybe_search(id);
            }
            WindowMessage::Undo => {
                if self.review.is_some() {
                    let target = self.game.moves().len().saturating_sub(1);
                    if self.review_ply(target) && self.review.is_none() {
                        return self.maybe_search(id);
                    }
                    return Task::none();
                }
                self.ui.invalidate();
                self.report = None;
                self.game.undo();
                self.ui.notice = "Move undone".into();
                return self.maybe_search(id);
            }
            WindowMessage::MoveTextChanged(value) => self.ui.move_input = value,
            WindowMessage::SubmitMove => {
                if self.ui.busy
                    || self.ui.pending_promotion.is_some()
                    || self.ui.confirmation.is_some()
                    || self.review.is_some()
                    || self.game.is_game_over()
                {
                    self.ui.notice = "Cannot move right now".into();
                    return Task::none();
                }
                let input = self.ui.move_input.trim().to_ascii_lowercase();
                if !input.is_ascii() || !(input.len() == 4 || input.len() == 5) {
                    self.ui.notice = "Enter a move like e2e4 or e7e8q".into();
                    return Task::none();
                }
                let from = input.get(..2).and_then(|v| v.parse::<Square>().ok());
                let to = input.get(2..4).and_then(|v| v.parse::<Square>().ok());
                if let (Some(from), Some(to)) = (from, to) {
                    if input.len() == 4 && self.game.legal_targets(from).contains(&to) {
                        self.ui.move_input.clear();
                        return self.move_piece(id, from, to);
                    }
                    if input.len() == 5 {
                        match self.game.play_uci(&input) {
                            Ok(()) => {
                                self.ui.move_input.clear();
                                self.review = None;
                                self.report = None;
                                self.invalidate();
                                self.ui.notice =
                                    format!("{:?} to move", self.game.position.side_to_move());
                                return self.maybe_search(id);
                            }
                            Err(error) => self.ui.notice = error,
                        }
                    } else {
                        self.ui.notice = "Illegal move".into();
                    }
                } else {
                    self.ui.notice = "Enter a move like e2e4 or e7e8q".into();
                }
            }
            WindowMessage::FenChanged(value) => self.ui.fen_input = value,
            WindowMessage::LoadFen => match Game::from_fen(&self.ui.fen_input) {
                Ok(game) => {
                    self.load_game(game, "FEN loaded as a new game");
                    return self.maybe_search(id);
                }
                Err(error) => self.ui.notice = error,
            },
            WindowMessage::CopyFen => {
                self.ui.notice = "Position FEN copied".into();
                return iced::clipboard::write(self.game.fen());
            }
            WindowMessage::ConfirmResult => {
                if let Some(Confirmation::ReplaceAnalysis) = self.ui.confirmation.take() {
                    if let Some(pending) = self.pending_replace.take() {
                        self.apply_copy(pending.game, pending.flipped);
                    }
                }
            }
            WindowMessage::CancelResult => {
                self.ui.confirmation = None;
                self.pending_replace = None;
            }
            WindowMessage::Report(generation, result) => {
                if generation != self.ui.generation {
                    return Task::none();
                }
                self.ui.busy = false;
                self.ui.search_cancel = None;
                self.ui.report_progress = None;
                match result {
                    Ok(report) => {
                        self.ui.notice =
                            format!("Game review complete: {} moves", report.moves.len());
                        self.report = Some(report);
                    }
                    Err(error) => self.ui.notice = error,
                }
            }
            WindowMessage::Engine(generation, result) => {
                if generation != self.ui.generation {
                    return Task::none();
                }
                self.ui.busy = false;
                self.ui.search_cancel = None;
                match result {
                    Ok(analysis) => {
                        self.ui.notice = format!(
                            "Evaluation (White): {} · depth {} · best {}",
                            analysis.score, analysis.depth, analysis.best_move
                        );
                        self.ui.hint = Some(analysis);
                    }
                    Err(error) => self.ui.notice = error,
                }
            }
            WindowMessage::Open => {
                let generation = self.ui.generation;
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
                    move |result| {
                        Message::Window(
                            id,
                            WindowMessage::Opened(
                                generation,
                                result.and_then(std::convert::identity),
                            ),
                        )
                    },
                );
            }
            WindowMessage::Opened(generation, result) => {
                if generation != self.ui.generation {
                    if matches!(result, Ok(Some(_))) {
                        self.ui.notice =
                            "Position changed while the dialog was open; PGN not loaded".into();
                    }
                    return Task::none();
                }
                match result {
                    Ok(Some(game)) => {
                        self.load_game(*game, "PGN loaded");
                        return self.maybe_search(id);
                    }
                    Ok(None) => {}
                    Err(error) => self.ui.notice = format!("Cannot open PGN: {error}"),
                }
            }
            WindowMessage::Save => {
                let pgn = self.full_game().to_pgn();
                let generation = self.ui.generation;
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
                    move |result| {
                        Message::Window(
                            id,
                            WindowMessage::Saved(
                                generation,
                                result.and_then(std::convert::identity),
                            ),
                        )
                    },
                );
            }
            WindowMessage::Saved(generation, result) => {
                if generation != self.ui.generation {
                    return Task::none();
                }
                match result {
                    Ok(true) => self.ui.notice = "PGN saved".into(),
                    Ok(false) => {}
                    Err(error) => self.ui.notice = format!("Cannot save PGN: {error}"),
                }
            }
            _ => {}
        }
        Task::none()
    }
}

impl LibraryWindow {
    fn update(&mut self, app: &mut App, _id: window::Id, message: WindowMessage) -> Task<Message> {
        match message {
            WindowMessage::LibraryTab(tab) => {
                if self.tab != tab {
                    self.tab = tab;
                    self.pending_resume = None;
                }
                if tab == LibraryTab::History {
                    app.reload_archive();
                    app.reload_sessions();
                }
            }
            WindowMessage::RequestResume(index) => {
                if self.tab == LibraryTab::History && index < app.session_entries.len() {
                    self.pending_resume = Some(index);
                }
            }
            WindowMessage::CancelResume => self.pending_resume = None,
            WindowMessage::ConfirmResume => {
                let Some(entry) = self
                    .pending_resume
                    .take()
                    .and_then(|index| app.session_entries.get(index).cloned())
                else {
                    return Task::none();
                };
                return app.deliver_resume(entry.session);
            }
            WindowMessage::OpenArchived(index) => {
                let Some(entry) = app.archive_entries.get(index).cloned() else {
                    return Task::none();
                };
                match Game::from_pgn(entry.pgn.as_bytes()) {
                    Ok(game) => {
                        self.pending_resume = None;
                        return app.deliver_archived_game(game);
                    }
                    Err(error) => {
                        app.history_warning = Some(format!("Cannot open saved game: {error}"));
                    }
                }
            }
            _ => {}
        }
        Task::none()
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

/// Pressable list rows in the Library: dark card with a 1px border that
/// brightens to the accent colour on hover, matching the panel cards.
fn list_row_style(_theme: &Theme, status: button::Status) -> button::Style {
    let (background, border) = match status {
        button::Status::Hovered => (
            Color::from_rgb8(41, 52, 49),
            Color::from_rgb8(142, 181, 123),
        ),
        button::Status::Pressed => (
            Color::from_rgb8(28, 36, 34),
            Color::from_rgb8(142, 181, 123),
        ),
        button::Status::Disabled => (Color::from_rgb8(28, 34, 33), Color::from_rgb8(45, 55, 53)),
        button::Status::Active => (Color::from_rgb8(33, 41, 40), Color::from_rgb8(52, 65, 61)),
    };
    button::Style {
        background: Some(background.into()),
        text_color: Color::from_rgb8(235, 238, 229),
        border: iced::border::rounded(8).width(1).color(border),
        ..button::Style::default()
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

/// Read-only view of one board window used by the canvas program. The board
/// draws from the same per-window state the side panel renders from.
struct Board<'a> {
    id: window::Id,
    game: &'a Game,
    selected: Option<Square>,
    pending_promotion: bool,
    busy: bool,
    flipped: bool,
    hint: Option<&'a Analysis>,
    pieces: PieceSet,
    board_theme: BoardTheme,
    coordinates: bool,
}
impl<'a> Board<'a> {
    fn new(
        id: window::Id,
        game: &'a Game,
        ui: &'a BoardUi,
        flipped: bool,
        preferences: &'a Preferences,
    ) -> Self {
        Self {
            id,
            game,
            selected: ui.selected,
            pending_promotion: ui.pending_promotion.is_some(),
            busy: ui.busy,
            flipped,
            hint: ui.hint.as_ref(),
            pieces: preferences.pieces,
            board_theme: preferences.board,
            coordinates: preferences.coordinates,
        }
    }
    fn square(&self, point: Point, size: f32) -> Option<Square> {
        if size <= 0.0 || !(0.0..size).contains(&point.x) || !(0.0..size).contains(&point.y) {
            return None;
        }
        let cell = size / 8.0;
        let x = (point.x / cell) as u8;
        let y = (point.y / cell) as u8;
        let (file, rank) = if self.flipped { (7 - x, y) } else { (x, 7 - y) };
        Square::try_index(usize::from(rank) * 8 + usize::from(file))
    }
    fn center(&self, sq: Square, size: f32) -> Point {
        let name = sq.to_string();
        let b = name.as_bytes();
        let (f, r) = (b[0] - b'a', b[1] - b'1');
        let (x, y) = if self.flipped { (7 - f, r) } else { (f, 7 - r) };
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
        let target = |message: WindowMessage| Message::Window(self.id, message);
        match event {
            canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let position = cursor.position_in(bounds)?;
                let sq = self.square(position, size)?;
                state.pressed = Some((sq, position));
                state.dragging = false;
                Some(canvas::Action::publish(target(WindowMessage::Click(sq))).and_capture())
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
                            canvas::Action::publish(target(WindowMessage::Drag(from, to)))
                                .and_capture(),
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
                && self.selected == Some(square)
                && !self.busy
                && !self.pending_promotion)
                .then(|| cursor.position_from(bounds.position()).map(|p| (square, p)))
                .flatten()
        });
        let targets = self
            .selected
            .map(|s| self.game.legal_targets(s))
            .unwrap_or_default();
        let last = self.game.last_move();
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
                let in_check = self.game.position.king(self.game.position.side_to_move()) == square
                    && !self.game.position.checkers().is_empty();
                let color = if in_check {
                    Color::from_rgb8(198, 105, 91)
                } else if self.selected == Some(square) {
                    Color::from_rgb8(225, 198, 108)
                } else if is_last {
                    if light {
                        Color::from_rgb8(211, 214, 139)
                    } else {
                        Color::from_rgb8(163, 179, 105)
                    }
                } else {
                    board_color(self.board_theme, light)
                };
                frame.fill_rectangle(top_left, Size::new(cell, cell), color);
                if targets.contains(&square) {
                    let center = Point::new(top_left.x + cell / 2.0, top_left.y + cell / 2.0);
                    if self.game.position.piece_on(square).is_some() {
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
                        self.game.position.color_on(square),
                        self.game.position.piece_on(square),
                    ) {
                        frame.draw_svg(
                            Rectangle {
                                x: top_left.x + cell * 0.025,
                                y: top_left.y + cell * 0.025,
                                width: cell * 0.95,
                                height: cell * 0.95,
                            },
                            piece_handle(self.pieces, color, piece),
                        );
                    }
                }
                let name = square.to_string();
                let label_color = if light {
                    Color::from_rgb8(99, 127, 101)
                } else {
                    Color::from_rgb8(226, 230, 208)
                };
                if self.coordinates && x == 0 {
                    frame.fill_text(canvas::Text {
                        content: name[1..2].into(),
                        position: Point::new(top_left.x + cell * 0.06, top_left.y + cell * 0.04),
                        size: (cell * 0.17).into(),
                        color: label_color,
                        ..canvas::Text::default()
                    });
                }
                if self.coordinates && y == 7 {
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
                self.game.position.color_on(square),
                self.game.position.piece_on(square),
            ) {
                frame.draw_svg(
                    Rectangle {
                        x: position.x - cell * 0.475,
                        y: position.y - cell * 0.475,
                        width: cell * 0.95,
                        height: cell * 0.95,
                    },
                    piece_handle(self.pieces, color, piece),
                );
            }
        }
        let hint = self.hint.and_then(|analysis| {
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

    fn open(app: &mut App, kind: WindowKind) -> window::Id {
        let _ = app.update(Message::OpenWindow(kind));
        app.window_id(kind).expect("window state must exist")
    }

    fn send(app: &mut App, id: window::Id, message: WindowMessage) {
        let _ = app.update(Message::Window(id, message));
    }

    fn stockfish_app() -> (App, window::Id) {
        let mut app = App::default();
        let id = open(&mut app, WindowKind::Stockfish);
        (app, id)
    }

    fn play(app: &App, id: window::Id) -> &PlayWindow {
        match &app.windows[&id] {
            WindowState::Stockfish(w) | WindowState::Local(w) => w,
            _ => panic!("not a play window"),
        }
    }
    fn play_mut(app: &mut App, id: window::Id) -> &mut PlayWindow {
        match app.windows.get_mut(&id) {
            Some(WindowState::Stockfish(w) | WindowState::Local(w)) => w,
            _ => panic!("not a play window"),
        }
    }
    fn analysis(app: &App, id: window::Id) -> &AnalysisWindow {
        match &app.windows[&id] {
            WindowState::Analysis(w) => w,
            _ => panic!("not an analysis window"),
        }
    }
    fn analysis_mut(app: &mut App, id: window::Id) -> &mut AnalysisWindow {
        match app.windows.get_mut(&id) {
            Some(WindowState::Analysis(w)) => w,
            _ => panic!("not an analysis window"),
        }
    }
    fn library_mut(app: &mut App, id: window::Id) -> &mut LibraryWindow {
        match app.windows.get_mut(&id) {
            Some(WindowState::Library(w)) => w,
            _ => panic!("not a library window"),
        }
    }
    fn board<'a>(app: &'a App, id: window::Id) -> Board<'a> {
        match &app.windows[&id] {
            WindowState::Stockfish(w) | WindowState::Local(w) => {
                Board::new(id, &w.game, &w.ui, w.flipped, &app.preferences)
            }
            WindowState::Analysis(w) => Board::new(id, &w.game, &w.ui, w.flipped, &app.preferences),
            WindowState::Library(_) => panic!("the Library window has no board"),
        }
    }
    fn set_panel_tab(app: &mut App, id: window::Id, tab: PanelTab) {
        match app.windows.get_mut(&id) {
            Some(WindowState::Stockfish(w) | WindowState::Local(w)) => w.ui.panel_tab = tab,
            Some(WindowState::Analysis(w)) => w.ui.panel_tab = tab,
            _ => panic!("not a board window"),
        }
    }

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

    // ----- F1 assertions, now addressed to individual native windows -----

    #[test]
    fn board_coordinates_follow_player_orientation() {
        let (mut app, sf) = stockfish_app();
        let b = board(&app, sf);
        assert_eq!(b.square(Point::new(0.0, 0.0), 512.0), Some(Square::A8));
        assert_eq!(b.square(Point::new(511.0, 511.0), 512.0), Some(Square::H1));
        assert_eq!(b.square(Point::new(512.0, 0.0), 512.0), None);
        assert_eq!(b.square(Point::new(-1.0, 0.0), 512.0), None);
        for size in [80.0, 300.0, 512.0, 900.0] {
            for square in [Square::A1, Square::E4, Square::H8] {
                assert_eq!(b.square(b.center(square, size), size), Some(square));
            }
        }
        play_mut(&mut app, sf).flipped = true;
        let b = board(&app, sf);
        assert_eq!(b.square(Point::new(0.0, 0.0), 512.0), Some(Square::H1));
        assert_eq!(b.square(Point::new(511.0, 511.0), 512.0), Some(Square::A8));
        for size in [80.0, 300.0, 512.0, 900.0] {
            for square in [Square::A1, Square::E4, Square::H8] {
                assert_eq!(b.square(b.center(square, size), size), Some(square));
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
        let sf = open(&mut app, WindowKind::Stockfish);
        let local = open(&mut app, WindowKind::Local);
        let an = open(&mut app, WindowKind::Analysis);
        play_mut(&mut app, sf).game.play_uci("e2e4").unwrap();
        let fen = play(&app, sf).game.fen();
        send(&mut app, sf, WindowMessage::Flip);
        assert!(play(&app, sf).flipped);
        assert_eq!(play(&app, sf).player, Player::White);
        assert_eq!(play(&app, sf).game.fen(), fen);
        // Flipping the Stockfish window does not touch the other windows.
        assert!(!play(&app, local).flipped);
        assert!(!analysis(&app, an).flipped);
        send(&mut app, sf, WindowMessage::Flip);
        assert!(!play(&app, sf).flipped);
    }

    #[test]
    fn appearance_preview_uses_initial_position_and_current_preferences() {
        let mut app = App::default();
        let local = open(&mut app, WindowKind::Local);
        let before = play(&app, local).game.fen();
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
        assert_eq!(play(&app, local).game.fen(), before);
        // The board drawn in a window uses the same shared preferences.
        let b = board(&app, local);
        assert_eq!(b.board_theme, BoardTheme::Walnut);
        assert_eq!(b.pieces, PieceSet::Meridian);
        assert!(!b.coordinates);
    }

    #[test]
    fn saved_session_requires_confirmation_and_restores_game_settings() {
        let mut app = App::default();
        let dir = temp_dir("session");
        app.session_dir = Some(dir.clone());
        let local = open(&mut app, WindowKind::Local);
        play_mut(&mut app, local).game.play_uci("e2e4").unwrap();
        play_mut(&mut app, local).depth = 6;
        play_mut(&mut app, local).flipped = true;
        let saved_fen = play(&app, local).game.fen();
        send(&mut app, local, WindowMessage::SaveSession);
        play_mut(&mut app, local).game.play_uci("e7e5").unwrap();
        let current_fen = play(&app, local).game.fen();
        let lib = open(&mut app, WindowKind::Library);
        assert_eq!(app.session_entries.len(), 1);
        send(&mut app, lib, WindowMessage::RequestResume(0));
        assert_eq!(library_mut(&mut app, lib).pending_resume, Some(0));
        send(&mut app, lib, WindowMessage::CancelResume);
        assert_eq!(library_mut(&mut app, lib).pending_resume, None);
        assert_eq!(play(&app, local).game.fen(), current_fen);
        send(&mut app, lib, WindowMessage::RequestResume(0));
        send(&mut app, lib, WindowMessage::ConfirmResume);
        assert_eq!(library_mut(&mut app, lib).pending_resume, None);
        assert_eq!(play(&app, local).game.fen(), saved_fen);
        assert_eq!(play(&app, local).depth, 6);
        assert!(play(&app, local).flipped);
        assert!(!play(&app, local).clock.enabled());
        assert!(app.settings_error.is_none());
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
        let (mut app, sf) = stockfish_app();
        play_mut(&mut app, sf).game =
            Game::from_pgn(b"[FEN \"7k/P7/5K2/8/8/8/8/8 w - - 0 1\"]\n\n*").unwrap();
        let before = play(&app, sf).game.fen();
        send(&mut app, sf, WindowMessage::Drag(Square::A7, Square::A8));
        assert_eq!(
            play(&app, sf).ui.pending_promotion,
            Some((Square::A7, Square::A8))
        );
        assert_eq!(play(&app, sf).game.fen(), before);
        send(&mut app, sf, WindowMessage::Click(Square::F6));
        assert_eq!(play(&app, sf).game.fen(), before);
        send(&mut app, sf, WindowMessage::CancelPromotion);
        assert_eq!(play(&app, sf).ui.pending_promotion, None);
        assert_eq!(play(&app, sf).ui.selected, None);
        send(&mut app, sf, WindowMessage::Drag(Square::A7, Square::A8));
        send(&mut app, sf, WindowMessage::Promote(Promotion::Knight));
        assert_eq!(
            play(&app, sf).game.position.piece_on(Square::A8),
            Some(Role::Knight)
        );
        assert_eq!(play(&app, sf).ui.pending_promotion, None);
    }

    #[test]
    fn text_move_validates_and_plays() {
        let (mut app, sf) = stockfish_app();
        send(&mut app, sf, WindowMessage::MoveTextChanged("bad".into()));
        send(&mut app, sf, WindowMessage::SubmitMove);
        assert_eq!(play(&app, sf).game.fen(), Game::default().fen());
        assert!(play(&app, sf).ui.notice.contains("Enter a move"));
        send(&mut app, sf, WindowMessage::MoveTextChanged("e2e4".into()));
        send(&mut app, sf, WindowMessage::SubmitMove);
        assert_eq!(play(&app, sf).game.moves(), ["e4"]);
        assert!(play(&app, sf).ui.move_input.is_empty());
        assert!(play(&app, sf).ui.busy);
    }

    #[test]
    fn canvas_drag_emits_click_and_drag_at_scaled_coordinates() {
        use iced::widget::canvas::Program;
        let (app, sf) = stockfish_app();
        let board = board(&app, sf);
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
        let published = action.into_inner().0.unwrap();
        assert!(
            matches!(&published, Message::Window(id, WindowMessage::Click(Square::E2)) if *id == sf),
            "click must target the window that owns the board"
        );
        let motion = canvas::Event::Mouse(mouse::Event::CursorMoved { position: to });
        let _ = board.update(&mut state, &motion, bounds, cursor(to));
        assert!(state.dragging);
        let release = canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        let action = board
            .update(&mut state, &release, bounds, cursor(to))
            .unwrap();
        let published = action.into_inner().0.unwrap();
        assert!(
            matches!(&published, Message::Window(id, WindowMessage::Drag(Square::E2, Square::E4)) if *id == sf)
        );
        assert!(!state.dragging);
        assert!(state.pressed.is_none());
    }

    #[test]
    fn game_review_does_not_interrupt_a_live_engine_move() {
        // In a Play window, a game-review message is ignored outright.
        let (mut app, sf) = stockfish_app();
        play_mut(&mut app, sf).game.play_uci("e2e4").unwrap();
        play_mut(&mut app, sf).ui.busy = true;
        let cancel = Arc::new(AtomicBool::new(false));
        play_mut(&mut app, sf).ui.search_cancel = Some(Arc::clone(&cancel));
        let generation = play(&app, sf).ui.generation;
        send(&mut app, sf, WindowMessage::AnalyzeGame);
        assert!(play(&app, sf).ui.busy);
        assert_eq!(play(&app, sf).ui.generation, generation);
        assert!(!cancel.load(Ordering::Relaxed));
        // In the Analysis window, a busy engine task blocks starting a game review.
        let an = open(&mut app, WindowKind::Analysis);
        analysis_mut(&mut app, an).game.play_uci("e2e4").unwrap();
        analysis_mut(&mut app, an).ui.busy = true;
        let cancel = Arc::new(AtomicBool::new(false));
        analysis_mut(&mut app, an).ui.search_cancel = Some(Arc::clone(&cancel));
        let generation = analysis(&app, an).ui.generation;
        send(&mut app, an, WindowMessage::AnalyzeGame);
        assert!(analysis(&app, an).ui.busy);
        assert_eq!(analysis(&app, an).ui.generation, generation);
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(analysis(&app, an).report.is_none());
        assert!(analysis(&app, an).ui.notice.contains("wait for the engine"));
    }

    #[test]
    fn game_report_review_and_cancellation_keep_position_safe() {
        let mut app = App::default();
        let an = open(&mut app, WindowKind::Analysis);
        analysis_mut(&mut app, an).game.play_uci("e2e4").unwrap();
        analysis_mut(&mut app, an).game.play_uci("e7e5").unwrap();
        let final_fen = analysis(&app, an).game.fen();
        analysis_mut(&mut app, an).report = Some(sample_report());
        send(&mut app, an, WindowMessage::ReportMove(0));
        assert_eq!(analysis(&app, an).game.fen(), Game::default().fen());
        assert_eq!(
            analysis(&app, an).ui.hint.as_ref().unwrap().best_move,
            "d2d4"
        );
        assert!(analysis(&app, an).report.is_some());
        assert!(analysis(&app, an).review.is_some());
        send(&mut app, an, WindowMessage::Review(2));
        assert_eq!(analysis(&app, an).game.fen(), final_fen);
        assert!(analysis(&app, an).review.is_none());
        // Returning to the latest ply in Analysis starts a fresh position search.
        assert!(analysis(&app, an).ui.busy);
        let cancel = Arc::new(AtomicBool::new(false));
        analysis_mut(&mut app, an).ui.search_cancel = Some(Arc::clone(&cancel));
        analysis_mut(&mut app, an).ui.report_progress = Some(Arc::new(AtomicUsize::new(1)));
        send(&mut app, an, WindowMessage::CancelAnalysis);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(analysis(&app, an).ui.report_progress.is_none());
        assert!(!analysis(&app, an).ui.busy);
        assert!(analysis(&app, an).ui.hint.is_none());
        send(&mut app, an, WindowMessage::New);
        assert!(analysis(&app, an).report.is_none());
        assert_eq!(analysis(&app, an).game.fen(), Game::default().fen());
        assert!(analysis(&app, an).game.moves().is_empty());
    }

    #[test]
    fn review_preserves_future_and_blocks_accidental_moves() {
        let (mut app, sf) = stockfish_app();
        play_mut(&mut app, sf).game.play_uci("e2e4").unwrap();
        play_mut(&mut app, sf).game.play_uci("e7e5").unwrap();
        let final_fen = play(&app, sf).game.fen();
        send(&mut app, sf, WindowMessage::Review(0));
        assert_eq!(play(&app, sf).game.fen(), Game::default().fen());
        assert!(play(&app, sf).review.is_some());
        send(&mut app, sf, WindowMessage::Drag(Square::D2, Square::D4));
        assert_eq!(play(&app, sf).game.fen(), Game::default().fen());
        send(&mut app, sf, WindowMessage::Review(1));
        assert_eq!(play(&app, sf).game.moves(), ["e4"]);
        send(&mut app, sf, WindowMessage::Review(2));
        assert_eq!(play(&app, sf).game.fen(), final_fen);
        assert!(play(&app, sf).review.is_none());
    }

    #[test]
    fn undo_takes_back_human_and_engine_moves_and_cancels_search() {
        let (mut app, sf) = stockfish_app();
        play_mut(&mut app, sf).game.play_uci("e2e4").unwrap();
        play_mut(&mut app, sf).game.play_uci("e7e5").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        play_mut(&mut app, sf).ui.search_cancel = Some(Arc::clone(&cancel));
        play_mut(&mut app, sf).ui.busy = true;
        let old_generation = play(&app, sf).ui.generation;
        send(&mut app, sf, WindowMessage::Undo);
        assert_eq!(play(&app, sf).game.fen(), Game::default().fen());
        assert!(cancel.load(Ordering::Relaxed));
        assert!(!play(&app, sf).ui.busy);
        assert_ne!(play(&app, sf).ui.generation, old_generation);
        send(
            &mut app,
            sf,
            WindowMessage::Engine(old_generation, Err("stale".into())),
        );
        assert_eq!(play(&app, sf).ui.notice, "Move undone");
    }

    #[test]
    fn local_game_endings_and_undo_do_not_start_the_engine() {
        let mut app = App::default();
        let local = open(&mut app, WindowKind::Local);
        send(
            &mut app,
            local,
            WindowMessage::MoveTextChanged("e2e4".into()),
        );
        send(&mut app, local, WindowMessage::SubmitMove);
        send(
            &mut app,
            local,
            WindowMessage::MoveTextChanged("e7e5".into()),
        );
        send(&mut app, local, WindowMessage::SubmitMove);
        assert_eq!(play(&app, local).game.moves(), ["e4", "e5"]);
        assert!(!play(&app, local).ui.busy);
        send(&mut app, local, WindowMessage::RequestDraw);
        assert_eq!(
            play(&app, local).ui.confirmation,
            Some(Confirmation::AgreeDraw)
        );
        send(&mut app, local, WindowMessage::CancelResult);
        assert!(!play(&app, local).game.is_game_over());
        send(&mut app, local, WindowMessage::RequestResign);
        assert_eq!(
            play(&app, local).ui.confirmation,
            Some(Confirmation::Resign(Side::White))
        );
        send(&mut app, local, WindowMessage::ConfirmResult);
        assert_eq!(play(&app, local).game.result(), "0-1");
        send(&mut app, local, WindowMessage::Undo);
        assert!(!play(&app, local).game.is_game_over());
        assert_eq!(play(&app, local).game.moves().len(), 2);
        assert!(!play(&app, local).ui.busy);
        assert_eq!(play(&app, local).last_archived_pgn, None);
    }

    #[test]
    fn fen_input_keeps_game_on_error_and_loads_valid_position() {
        let (mut app, sf) = stockfish_app();
        let local = open(&mut app, WindowKind::Local);
        let original = play(&app, local).game.fen();
        send(&mut app, local, WindowMessage::FenChanged("bad fen".into()));
        send(&mut app, local, WindowMessage::LoadFen);
        assert_eq!(play(&app, local).game.fen(), original);
        let fen = "r3k2r/8/8/8/8/8/8/R3K2R w KQkq - 0 1";
        send(&mut app, local, WindowMessage::FenChanged(fen.into()));
        send(&mut app, local, WindowMessage::LoadFen);
        assert_eq!(play(&app, local).game.fen(), fen);
        assert_eq!(play(&app, sf).game.fen(), Game::default().fen());
        assert_eq!(
            play(&app, sf).ui.notice,
            "Choose a piece to see legal moves"
        );
        assert!(!play(&app, local).ui.busy);
    }

    #[test]
    fn local_clock_blocks_paused_moves_switches_and_pauses_for_review() {
        let mut app = App::default();
        let local = open(&mut app, WindowKind::Local);
        send(
            &mut app,
            local,
            WindowMessage::ClockPreset(ClockPreset::ThreePlusTwo),
        );
        send(&mut app, local, WindowMessage::Drag(Square::E2, Square::E4));
        assert!(play(&app, local).game.moves().is_empty());
        send(&mut app, local, WindowMessage::ClockToggle);
        send(&mut app, local, WindowMessage::Drag(Square::E2, Square::E4));
        assert_eq!(play(&app, local).game.moves(), ["e4"]);
        assert_eq!(play(&app, local).clock.running_side(), Some(Side::Black));
        send(&mut app, local, WindowMessage::Review(0));
        assert_eq!(play(&app, local).clock.running_side(), None);
        send(&mut app, local, WindowMessage::Review(1));
        assert_eq!(play(&app, local).clock.running_side(), None);
        send(&mut app, local, WindowMessage::Undo);
        assert_eq!(
            play(&app, local).clock.remaining(Side::White),
            Duration::from_secs(180)
        );
        assert_eq!(play(&app, local).clock.running_side(), None);
    }

    #[test]
    fn clock_flags_before_accepting_a_late_move() {
        let mut app = App::default();
        let local = open(&mut app, WindowKind::Local);
        play_mut(&mut app, local).clock = Clock::new(ClockPreset::ThreePlusTwo);
        play_mut(&mut app, local)
            .clock
            .start(Side::White, Instant::now() - Duration::from_secs(181));
        send(&mut app, local, WindowMessage::Drag(Square::E2, Square::E4));
        assert!(play(&app, local).game.moves().is_empty());
        assert_eq!(play(&app, local).game.result(), "0-1");
        assert!(play(&app, local).game.is_game_over());
        assert!(play(&app, local).ui.notice.contains("ran out of time"));
    }

    #[test]
    fn update_result_is_independent_of_game_state() {
        let (mut app, sf) = stockfish_app();
        app.update_checking = true;
        let _ = app.update(Message::UpdateChecked(Ok(UpdateStatus::Available(
            "1.0.0".into(),
        ))));
        assert!(!app.update_checking);
        assert!(matches!(
            app.update_status,
            Some(Ok(UpdateStatus::Available(_)))
        ));
        assert_eq!(play(&app, sf).game.fen(), Game::default().fen());
    }

    #[test]
    fn separate_windows_keep_their_own_games_and_engine_tasks() {
        let mut app = App::default();
        let sf = open(&mut app, WindowKind::Stockfish);
        play_mut(&mut app, sf).game.play_uci("e2e4").unwrap();
        play_mut(&mut app, sf).ui.busy = true;
        let cancel = Arc::new(AtomicBool::new(false));
        play_mut(&mut app, sf).ui.search_cancel = Some(Arc::clone(&cancel));
        let sf_generation = play(&app, sf).ui.generation;
        // Work in the Local and Analysis windows must not disturb the Stockfish search.
        let local = open(&mut app, WindowKind::Local);
        send(&mut app, local, WindowMessage::Drag(Square::D2, Square::D4));
        let an = open(&mut app, WindowKind::Analysis);
        send(&mut app, an, WindowMessage::Drag(Square::G1, Square::F3));
        assert!(play(&app, sf).ui.busy);
        assert!(!cancel.load(Ordering::Relaxed));
        assert_eq!(play(&app, sf).ui.generation, sf_generation);
        assert_eq!(play(&app, local).game.moves(), ["d4"]);
        assert_eq!(analysis(&app, an).game.moves(), ["Nf3"]);
        assert!(analysis(&app, an).ui.busy);
        // A result tagged with the Stockfish window is applied there only.
        send(
            &mut app,
            sf,
            WindowMessage::Engine(
                sf_generation,
                Ok(Analysis {
                    best_move: "e7e5".into(),
                    score: "0.20".into(),
                    depth: 4,
                }),
            ),
        );
        assert_eq!(play(&app, sf).game.moves(), ["e4", "e5"]);
        assert!(!play(&app, sf).ui.busy);
        // Analysis never auto-plays the engine's suggestion and keeps waiting.
        assert_eq!(analysis(&app, an).game.moves(), ["Nf3"]);
        assert!(analysis(&app, an).ui.hint.is_none());
        assert!(analysis(&app, an).ui.busy);
    }

    #[test]
    fn completed_games_are_archived_once_and_open_for_analysis() {
        let mut app = App::default();
        let local = open(&mut app, WindowKind::Local);
        let dir = temp_dir("history");
        app.archive_dir = Some(dir.clone());
        play_mut(&mut app, local).game.play_uci("e2e4").unwrap();
        send(&mut app, local, WindowMessage::RequestDraw);
        send(&mut app, local, WindowMessage::ConfirmResult);
        send(&mut app, local, WindowMessage::Flip);
        assert_eq!(archive::load(&dir).unwrap().0.len(), 1);
        let lib = open(&mut app, WindowKind::Library);
        assert_eq!(app.archive_entries.len(), 1);
        send(&mut app, lib, WindowMessage::OpenArchived(0));
        let an = app
            .window_id(WindowKind::Analysis)
            .expect("opening an archived game must open the Analysis window");
        assert_eq!(analysis(&app, an).game.result(), "1/2-1/2");
        assert_eq!(
            analysis(&app, an).ui.notice,
            "Archived game loaded for analysis"
        );
        // The Library window stays a Library; History is not part of any board window.
        assert_eq!(app.windows[&lib].kind(), WindowKind::Library);
        // The archived game is an Analysis copy; the live Local game is still over.
        send(&mut app, an, WindowMessage::Undo);
        assert!(!analysis(&app, an).game.is_game_over());
        assert!(play(&app, local).game.is_game_over());
        // The Local window still owns its own (finished) game and orientation.
        assert_eq!(app.window_id(WindowKind::Local), Some(local));
        assert!(play(&app, local).flipped);
        assert_eq!(archive::load(&dir).unwrap().0.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn all_windows_construct_at_narrow_and_maximized_sizes() {
        let mut app = App::default();
        let sf = open(&mut app, WindowKind::Stockfish);
        let local = open(&mut app, WindowKind::Local);
        let an = open(&mut app, WindowKind::Analysis);
        let lib = open(&mut app, WindowKind::Library);
        let sizes = [
            Size::new(520.0, 500.0),
            Size::new(1200.0, 800.0),
            Size::new(1920.0, 1080.0),
        ];
        play_mut(&mut app, sf).game.play_uci("e2e4").unwrap();
        play_mut(&mut app, sf).game.play_uci("e7e5").unwrap();
        play_mut(&mut app, local).game.play_uci("d2d4").unwrap();
        analysis_mut(&mut app, an).game.play_uci("e2e4").unwrap();
        analysis_mut(&mut app, an).report = Some(sample_report());
        for size in sizes {
            for id in [sf, local, an] {
                for tab in [PanelTab::Moves, PanelTab::Actions, PanelTab::Position] {
                    set_panel_tab(&mut app, id, tab);
                    let _ = app.layout(id, size);
                }
            }
            for tab in [LibraryTab::History, LibraryTab::Settings] {
                library_mut(&mut app, lib).tab = tab;
                let _ = app.layout(lib, size);
            }
            // Confirmation prompts in each board window.
            for (id, confirmation) in [
                (sf, Confirmation::Resign(Side::White)),
                (local, Confirmation::AgreeDraw),
                (an, Confirmation::ReplaceAnalysis),
            ] {
                match app.windows.get_mut(&id) {
                    Some(WindowState::Stockfish(w) | WindowState::Local(w)) => {
                        w.ui.confirmation = Some(confirmation)
                    }
                    Some(WindowState::Analysis(w)) => w.ui.confirmation = Some(confirmation),
                    _ => unreachable!(),
                }
                for tab in [PanelTab::Moves, PanelTab::Actions] {
                    set_panel_tab(&mut app, id, tab);
                    let _ = app.layout(id, size);
                }
                match app.windows.get_mut(&id) {
                    Some(WindowState::Stockfish(w) | WindowState::Local(w)) => {
                        w.ui.confirmation = None
                    }
                    Some(WindowState::Analysis(w)) => w.ui.confirmation = None,
                    _ => unreachable!(),
                }
            }
            // Promotion overlay, pending incoming game, pending resume and update status.
            play_mut(&mut app, sf).ui.pending_promotion = Some((Square::A7, Square::A8));
            analysis_mut(&mut app, an).pending_replace = Some(PendingCopy {
                game: Game::default(),
                flipped: true,
            });
            analysis_mut(&mut app, an).ui.confirmation = Some(Confirmation::ReplaceAnalysis);
            library_mut(&mut app, lib).pending_resume = Some(0);
            library_mut(&mut app, lib).tab = LibraryTab::History;
            set_panel_tab(&mut app, sf, PanelTab::Moves);
            set_panel_tab(&mut app, an, PanelTab::Moves);
            for id in [sf, an, lib] {
                let _ = app.layout(id, size);
            }
            for status in [
                None,
                Some(Ok(UpdateStatus::Available("1.0.0".into()))),
                Some(Ok(UpdateStatus::Current("0.7.0".into()))),
                Some(Err("offline".into())),
            ] {
                app.update_status = status;
                library_mut(&mut app, lib).tab = LibraryTab::Settings;
                let _ = app.layout(lib, size);
            }
            play_mut(&mut app, sf).ui.pending_promotion = None;
            analysis_mut(&mut app, an).pending_replace = None;
            analysis_mut(&mut app, an).ui.confirmation = None;
            library_mut(&mut app, lib).pending_resume = None;
            // Unknown/closing window ids render a harmless fallback.
            let _ = app.layout(window::Id::unique(), size);
        }
    }

    #[test]
    fn engine_reply_is_applied_and_error_is_shown() {
        let (mut app, sf) = stockfish_app();
        play_mut(&mut app, sf).game.play_uci("e2e4").unwrap();
        play_mut(&mut app, sf).ui.busy = true;
        let generation = play(&app, sf).ui.generation;
        send(
            &mut app,
            sf,
            WindowMessage::Engine(
                generation,
                Ok(Analysis {
                    best_move: "e7e5".into(),
                    score: "0.00".into(),
                    depth: 4,
                }),
            ),
        );
        assert_eq!(play(&app, sf).game.moves(), ["e4", "e5"]);
        assert!(!play(&app, sf).ui.busy);
        send(
            &mut app,
            sf,
            WindowMessage::Engine(generation, Err("engine unavailable".into())),
        );
        assert_eq!(play(&app, sf).ui.notice, "engine unavailable");
    }

    // ----- F1 invariants, addressed to native windows -----

    #[test]
    fn board_clicks_and_panel_fields_read_the_same_window_state() {
        let mut app = App::default();
        let sf = open(&mut app, WindowKind::Stockfish);
        let local = open(&mut app, WindowKind::Local);
        send(&mut app, local, WindowMessage::Click(Square::E2));
        assert_eq!(play(&app, local).ui.selected, Some(Square::E2));
        assert!(play(&app, local)
            .game
            .legal_targets(Square::E2)
            .contains(&Square::E4));
        send(&mut app, local, WindowMessage::Click(Square::E4));
        assert_eq!(play(&app, local).ui.selected, None);
        assert_eq!(play(&app, local).game.moves(), ["e4"]);
        assert_eq!(play(&app, local).full_game().numbered_moves(), ["1. e4"]);
        assert_eq!(play(&app, local).ui.notice, "Black to move");
        // The move belongs to the Local window; the Stockfish window is untouched.
        assert!(play(&app, sf).game.moves().is_empty());
        assert_eq!(
            play(&app, sf).ui.notice,
            "Choose a piece to see legal moves"
        );
    }

    #[test]
    fn stockfish_and_local_windows_keep_independent_moves_clocks_and_orientation() {
        let mut app = App::default();
        let sf = open(&mut app, WindowKind::Stockfish);
        let local = open(&mut app, WindowKind::Local);
        send(&mut app, sf, WindowMessage::Drag(Square::E2, Square::E4));
        assert_eq!(play(&app, sf).game.moves(), ["e4"]);
        assert!(play(&app, sf).ui.busy);
        send(&mut app, sf, WindowMessage::Flip);
        assert!(play(&app, sf).flipped);
        // The Local window is untouched by Stockfish activity.
        assert!(play(&app, local).game.moves().is_empty());
        assert!(!play(&app, local).flipped);
        assert!(!play(&app, local).ui.busy);
        assert!(!play(&app, local).clock.enabled());
        // Local window: own game, orientation and clock.
        send(&mut app, local, WindowMessage::Flip);
        send(
            &mut app,
            local,
            WindowMessage::ClockPreset(ClockPreset::ThreePlusTwo),
        );
        send(&mut app, local, WindowMessage::ClockToggle);
        send(&mut app, local, WindowMessage::Drag(Square::D2, Square::D4));
        assert_eq!(play(&app, local).game.moves(), ["d4"]);
        assert!(play(&app, local).flipped);
        assert!(play(&app, local).clock.enabled());
        assert_eq!(play(&app, local).clock.running_side(), Some(Side::Black));
        assert_eq!(play(&app, sf).game.moves(), ["e4"]);
        assert!(play(&app, sf).flipped);
        assert!(!play(&app, sf).clock.enabled());
        // A global tick drives the Local clock only and leaves Stockfish thinking.
        let _ = app.subscription();
        let _ = app.update(Message::Tick);
        assert_eq!(play(&app, local).clock.running_side(), Some(Side::Black));
        assert!(play(&app, local).clock.remaining(Side::Black) <= Duration::from_secs(180));
        assert!(play(&app, sf).ui.busy);
        send(&mut app, local, WindowMessage::ClockToggle);
        assert_eq!(play(&app, local).clock.running_side(), None);
        let _ = app.update(Message::Tick);
        assert_eq!(play(&app, local).clock.running_side(), None);
        let _ = app.subscription();
    }

    #[test]
    fn play_as_only_resets_an_unstarted_game() {
        let (mut app, sf) = stockfish_app();
        let local = open(&mut app, WindowKind::Local);
        // Selecting the current side again is never a reset.
        send(&mut app, sf, WindowMessage::Player(Player::White));
        send(&mut app, sf, WindowMessage::Drag(Square::E2, Square::E4));
        assert_eq!(play(&app, sf).game.moves(), ["e4"]);
        send(&mut app, sf, WindowMessage::Player(Player::White));
        assert_eq!(play(&app, sf).game.moves(), ["e4"]);
        // A started game refuses a side change instead of silently discarding it.
        send(&mut app, sf, WindowMessage::Player(Player::Black));
        assert_eq!(play(&app, sf).game.moves(), ["e4"]);
        assert_eq!(play(&app, sf).player, Player::White);
        assert!(!play(&app, sf).flipped);
        assert!(play(&app, sf).ui.notice.contains("new game"));
        // Player messages only apply to the Stockfish window.
        send(&mut app, local, WindowMessage::Player(Player::Black));
        assert_eq!(play(&app, local).player, Player::White);
        assert!(!play(&app, local).flipped);
        assert_eq!(
            play(&app, local).ui.notice,
            "Choose a piece to see legal moves"
        );
    }

    #[test]
    fn play_as_change_before_the_first_move_starts_a_fresh_game() {
        let (mut app, sf) = stockfish_app();
        send(&mut app, sf, WindowMessage::Player(Player::Black));
        assert_eq!(play(&app, sf).player, Player::Black);
        assert!(play(&app, sf).flipped);
        assert!(play(&app, sf).game.moves().is_empty());
        assert_eq!(play(&app, sf).game.fen(), Game::default().fen());
        assert!(play(&app, sf).ui.busy, "Stockfish moves first as White");
        let old_generation = play(&app, sf).ui.generation;
        send(&mut app, sf, WindowMessage::Player(Player::White));
        assert_eq!(play(&app, sf).player, Player::White);
        assert!(!play(&app, sf).flipped);
        assert!(!play(&app, sf).ui.busy);
        assert_ne!(play(&app, sf).ui.generation, old_generation);
        assert!(play(&app, sf).game.moves().is_empty());
        assert!(play(&app, sf).ui.notice.contains("you play White"));
    }

    #[test]
    fn copy_to_analysis_opens_or_reuses_the_analysis_window_and_confirms_there() {
        let mut app = App::default();
        let local = open(&mut app, WindowKind::Local);
        send(&mut app, local, WindowMessage::Drag(Square::E2, Square::E4));
        send(&mut app, local, WindowMessage::Drag(Square::E7, Square::E5));
        send(&mut app, local, WindowMessage::Drag(Square::D2, Square::D4));
        send(&mut app, local, WindowMessage::Flip);
        assert!(app.window_id(WindowKind::Analysis).is_none());
        // The first copy opens the Analysis window and delivers the line immediately.
        send(&mut app, local, WindowMessage::CopyToAnalysis);
        let an = app
            .window_id(WindowKind::Analysis)
            .expect("copy must open the Analysis window");
        assert_eq!(analysis(&app, an).game.moves(), ["e4", "e5", "d4"]);
        assert!(analysis(&app, an).flipped);
        assert!(analysis(&app, an).ui.confirmation.is_none());
        assert_eq!(play(&app, local).game.moves(), ["e4", "e5", "d4"]);
        // Analysis works on its own line; a second copy must ask inside Analysis.
        send(&mut app, an, WindowMessage::Drag(Square::E5, Square::D4));
        assert_eq!(analysis(&app, an).game.moves(), ["e4", "e5", "d4", "exd4"]);
        assert!(analysis(&app, an).ui.busy);
        send(&mut app, local, WindowMessage::Drag(Square::C7, Square::C5));
        assert_eq!(play(&app, local).game.moves(), ["e4", "e5", "d4", "c5"]);
        send(&mut app, local, WindowMessage::CopyToAnalysis);
        assert_eq!(
            app.window_id(WindowKind::Analysis),
            Some(an),
            "existing Analysis window is reused"
        );
        assert_eq!(
            analysis(&app, an).ui.confirmation,
            Some(Confirmation::ReplaceAnalysis)
        );
        assert_eq!(
            analysis(&app, an)
                .pending_replace
                .as_ref()
                .unwrap()
                .game
                .moves(),
            ["e4", "e5", "d4", "c5"]
        );
        // The question lives only in the banner; the status line stays neutral.
        assert_eq!(
            analysis(&app, an).ui.notice,
            "Incoming game from Play — waiting for your decision"
        );
        assert!(!analysis(&app, an)
            .ui
            .notice
            .contains("Replace the Analysis board"));
        assert_eq!(analysis(&app, an).game.moves(), ["e4", "e5", "d4", "exd4"]);
        // The prompt lives in Analysis and blocks its board.
        send(&mut app, an, WindowMessage::Drag(Square::D2, Square::D3));
        assert_eq!(
            analysis(&app, an).ui.confirmation,
            Some(Confirmation::ReplaceAnalysis)
        );
        assert!(analysis(&app, an).ui.notice.contains("incoming game"));
        // Cancel in the Play window does not answer the Analysis prompt.
        send(&mut app, local, WindowMessage::CancelResult);
        assert_eq!(
            analysis(&app, an).ui.confirmation,
            Some(Confirmation::ReplaceAnalysis)
        );
        send(&mut app, an, WindowMessage::CancelResult);
        assert!(analysis(&app, an).ui.confirmation.is_none());
        assert!(analysis(&app, an).pending_replace.is_none());
        assert_eq!(analysis(&app, an).game.moves(), ["e4", "e5", "d4", "exd4"]);
        // Confirming in Analysis replaces only the Analysis board.
        send(&mut app, local, WindowMessage::CopyToAnalysis);
        send(&mut app, an, WindowMessage::ConfirmResult);
        assert!(analysis(&app, an).ui.confirmation.is_none());
        assert!(analysis(&app, an).pending_replace.is_none());
        assert!(analysis(&app, an).ui.hint.is_none());
        assert!(!analysis(&app, an).ui.busy);
        assert_eq!(analysis(&app, an).game.moves(), ["e4", "e5", "d4", "c5"]);
        assert!(analysis(&app, an).review.is_none());
        assert!(analysis(&app, an).report.is_none());
        assert_eq!(play(&app, local).game.moves(), ["e4", "e5", "d4", "c5"]);
    }

    #[test]
    fn closing_windows_cancels_tasks_keeps_other_windows_and_exits_on_last() {
        let mut app = App::default();
        let sf = open(&mut app, WindowKind::Stockfish);
        let an = open(&mut app, WindowKind::Analysis);
        let lib = open(&mut app, WindowKind::Library);
        play_mut(&mut app, sf).game.play_uci("e2e4").unwrap();
        play_mut(&mut app, sf).ui.busy = true;
        play_mut(&mut app, sf).ui.selected = Some(Square::D2);
        let sf_cancel = Arc::new(AtomicBool::new(false));
        play_mut(&mut app, sf).ui.search_cancel = Some(Arc::clone(&sf_cancel));
        analysis_mut(&mut app, an).game.play_uci("d2d4").unwrap();
        analysis_mut(&mut app, an).ui.busy = true;
        analysis_mut(&mut app, an).ui.report_progress = Some(Arc::new(AtomicUsize::new(3)));
        let an_cancel = Arc::new(AtomicBool::new(false));
        analysis_mut(&mut app, an).ui.search_cancel = Some(Arc::clone(&an_cancel));
        // Closing the Library window never touches the games.
        let _ = app.update(Message::WindowCloseRequested(lib));
        assert!(!app.windows.contains_key(&lib));
        assert!(!app.exit_requested);
        assert_eq!(play(&app, sf).game.moves(), ["e4"]);
        let _ = app.update(Message::WindowClosed(lib));
        assert!(!app.exit_requested);
        // Closing Analysis cancels its running task and drops only its state.
        let _ = app.update(Message::WindowCloseRequested(an));
        assert!(an_cancel.load(Ordering::Relaxed));
        assert!(!app.windows.contains_key(&an));
        assert!(!app.exit_requested);
        assert_eq!(play(&app, sf).game.moves(), ["e4"]);
        assert!(play(&app, sf).ui.busy);
        assert_eq!(play(&app, sf).ui.selected, Some(Square::D2));
        assert!(!sf_cancel.load(Ordering::Relaxed));
        // A late result addressed to the closed Analysis window is ignored.
        send(&mut app, an, WindowMessage::Report(0, Ok(sample_report())));
        assert!(!app.windows.contains_key(&an));
        assert_eq!(app.windows.len(), 1);
        // Closing the last window cancels its task and requests application exit.
        let _ = app.update(Message::WindowCloseRequested(sf));
        assert!(sf_cancel.load(Ordering::Relaxed));
        assert!(app.windows.is_empty());
        assert!(app.exit_requested);
        // Late engine results and duplicate notifications are harmless.
        send(
            &mut app,
            sf,
            WindowMessage::Engine(
                0,
                Ok(Analysis {
                    best_move: "e7e5".into(),
                    score: "0".into(),
                    depth: 1,
                }),
            ),
        );
        assert!(app.windows.is_empty());
        let _ = app.update(Message::WindowClosed(sf));
        let _ = app.update(Message::WindowCloseRequested(an));
        assert!(app.windows.is_empty());
        assert!(app.exit_requested);
    }

    #[test]
    fn opening_an_already_open_window_reuses_its_id() {
        let mut app = App::default();
        let sf = open(&mut app, WindowKind::Stockfish);
        assert_eq!(app.windows.len(), 1);
        let _ = app.update(Message::OpenWindow(WindowKind::Stockfish));
        assert_eq!(app.window_id(WindowKind::Stockfish), Some(sf));
        assert_eq!(app.windows.len(), 1);
        play_mut(&mut app, sf).ui.selected = Some(Square::E2);
        let _ = app.update(Message::OpenWindow(WindowKind::Stockfish));
        assert_eq!(play(&app, sf).ui.selected, Some(Square::E2));
        let local = open(&mut app, WindowKind::Local);
        let an = open(&mut app, WindowKind::Analysis);
        let an_again = open(&mut app, WindowKind::Analysis);
        assert_eq!(an, an_again);
        let lib = open(&mut app, WindowKind::Library);
        let lib_again = open(&mut app, WindowKind::Library);
        assert_eq!(lib, lib_again);
        assert_eq!(app.windows.len(), 4);
        let ids: std::collections::HashSet<_> = [sf, local, an, lib].into_iter().collect();
        assert_eq!(ids.len(), 4);
        // Closing one window frees its kind so the next request allocates a new Id.
        let _ = app.update(Message::WindowCloseRequested(an));
        let reopened = open(&mut app, WindowKind::Analysis);
        assert_ne!(reopened, an);
        assert_eq!(app.windows.len(), 4);
    }

    #[test]
    fn engine_and_report_results_are_scoped_to_window_and_generation() {
        let mut app = App::default();
        let sf = open(&mut app, WindowKind::Stockfish);
        let an = open(&mut app, WindowKind::Analysis);
        send(&mut app, sf, WindowMessage::Drag(Square::E2, Square::E4));
        send(&mut app, an, WindowMessage::Drag(Square::D2, Square::D4));
        let sf_generation = play(&app, sf).ui.generation;
        let an_generation = analysis(&app, an).ui.generation;
        // Stale generations are ignored even when addressed to the right window.
        send(
            &mut app,
            an,
            WindowMessage::Engine(
                an_generation.wrapping_sub(1),
                Ok(Analysis {
                    best_move: "g8f6".into(),
                    score: "0.1".into(),
                    depth: 4,
                }),
            ),
        );
        assert!(analysis(&app, an).ui.hint.is_none());
        assert!(analysis(&app, an).ui.busy);
        send(
            &mut app,
            an,
            WindowMessage::Report(an_generation.wrapping_sub(1), Ok(sample_report())),
        );
        assert!(analysis(&app, an).report.is_none());
        // Each result applies only to the window it is addressed to.
        send(
            &mut app,
            sf,
            WindowMessage::Engine(
                sf_generation,
                Ok(Analysis {
                    best_move: "e7e5".into(),
                    score: "0.25".into(),
                    depth: 4,
                }),
            ),
        );
        assert_eq!(play(&app, sf).game.moves(), ["e4", "e5"]);
        assert!(!play(&app, sf).ui.busy);
        assert!(play(&app, sf).ui.hint.is_none());
        assert!(analysis(&app, an).ui.busy);
        assert!(analysis(&app, an).ui.hint.is_none());
        assert_eq!(analysis(&app, an).game.moves(), ["d4"]);
        send(
            &mut app,
            an,
            WindowMessage::Engine(
                an_generation,
                Ok(Analysis {
                    best_move: "d7d5".into(),
                    score: "0.30".into(),
                    depth: 6,
                }),
            ),
        );
        assert_eq!(
            analysis(&app, an).ui.hint.as_ref().unwrap().best_move,
            "d7d5"
        );
        assert!(!analysis(&app, an).ui.busy);
        assert_eq!(
            analysis(&app, an).game.moves(),
            ["d4"],
            "Analysis never auto-plays the engine move"
        );
        assert_eq!(play(&app, sf).game.moves(), ["e4", "e5"]);
        send(
            &mut app,
            an,
            WindowMessage::Report(an_generation, Ok(sample_report())),
        );
        assert!(analysis(&app, an).report.is_some());
        assert!(play(&app, sf).ui.hint.is_none());
    }

    #[test]
    fn history_resume_targets_the_matching_play_window_and_reopens_it_when_closed() {
        let mut app = App::default();
        let dir = temp_dir("resume");
        app.session_dir = Some(dir.clone());
        let local = open(&mut app, WindowKind::Local);
        let sf = open(&mut app, WindowKind::Stockfish);
        let an = open(&mut app, WindowKind::Analysis);
        send(&mut app, local, WindowMessage::Drag(Square::E2, Square::E4));
        let saved_local = play(&app, local).game.fen();
        send(&mut app, local, WindowMessage::SaveSession);
        send(&mut app, local, WindowMessage::Drag(Square::E7, Square::E5));
        assert_eq!(play(&app, local).game.moves(), ["e4", "e5"]);
        play_mut(&mut app, sf).game.play_uci("d2d4").unwrap();
        analysis_mut(&mut app, an).game.play_uci("g1f3").unwrap();
        let lib = open(&mut app, WindowKind::Library);
        assert_eq!(app.session_entries.len(), 1);
        // Only the History tab shows and accepts resume requests.
        send(
            &mut app,
            lib,
            WindowMessage::LibraryTab(LibraryTab::Settings),
        );
        send(&mut app, lib, WindowMessage::RequestResume(0));
        assert_eq!(library_mut(&mut app, lib).pending_resume, None);
        send(
            &mut app,
            lib,
            WindowMessage::LibraryTab(LibraryTab::History),
        );
        send(&mut app, lib, WindowMessage::RequestResume(0));
        assert_eq!(library_mut(&mut app, lib).pending_resume, Some(0));
        send(&mut app, lib, WindowMessage::ConfirmResume);
        assert_eq!(library_mut(&mut app, lib).pending_resume, None);
        assert_eq!(play(&app, local).game.fen(), saved_local);
        assert!(!play(&app, local).clock.enabled());
        assert_eq!(play(&app, sf).game.moves(), ["d4"]);
        assert_eq!(analysis(&app, an).game.moves(), ["Nf3"]);
        assert_eq!(
            app.window_id(WindowKind::Local),
            Some(local),
            "the existing Local window is reused"
        );
        assert_eq!(app.windows.len(), 4);
        // With the Local window closed, resuming reopens it with the saved session.
        let _ = app.update(Message::WindowCloseRequested(local));
        assert!(!app.windows.contains_key(&local));
        send(&mut app, lib, WindowMessage::RequestResume(0));
        send(&mut app, lib, WindowMessage::ConfirmResume);
        let reopened = app
            .window_id(WindowKind::Local)
            .expect("resume must reopen the closed Local window");
        assert_ne!(reopened, local);
        assert_eq!(play(&app, reopened).game.fen(), saved_local);
        assert_eq!(
            play(&app, reopened).ui.notice,
            "Session restored; clock is off"
        );
        assert_eq!(play(&app, sf).game.moves(), ["d4"]);
        assert_eq!(analysis(&app, an).game.moves(), ["Nf3"]);
        assert!(!app.exit_requested);
        assert_eq!(app.windows.len(), 4);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn depth_is_per_window_and_invalidates_only_its_review() {
        let (mut app, sf) = stockfish_app();
        let local = open(&mut app, WindowKind::Local);
        let an = open(&mut app, WindowKind::Analysis);
        analysis_mut(&mut app, an).game.play_uci("e2e4").unwrap();
        analysis_mut(&mut app, an).report = Some(sample_report());
        send(&mut app, an, WindowMessage::Depth(14));
        assert_eq!(analysis(&app, an).depth, 14);
        assert!(analysis(&app, an).report.is_none());
        assert!(analysis(&app, an).ui.busy);
        assert_eq!(play(&app, sf).depth, 10);
        send(&mut app, sf, WindowMessage::Depth(6));
        assert_eq!(play(&app, sf).depth, 6);
        assert!(!play(&app, sf).ui.busy);
        assert_eq!(play(&app, local).depth, 10);
        assert_eq!(analysis(&app, an).depth, 14);
        send(&mut app, sf, WindowMessage::Depth(0));
        assert_eq!(play(&app, sf).depth, 6);
    }

    #[test]
    fn stale_review_results_and_mismatched_report_rows_are_rejected() {
        let mut app = App::default();
        let an = open(&mut app, WindowKind::Analysis);
        analysis_mut(&mut app, an).game.play_uci("e2e4").unwrap();
        analysis_mut(&mut app, an).game.play_uci("e7e5").unwrap();
        let generation = analysis(&app, an).ui.generation;
        send(
            &mut app,
            an,
            WindowMessage::Report(generation, Ok(sample_report())),
        );
        assert!(analysis(&app, an).report.is_some());
        // A line change cancels and invalidates the review that was running.
        let stale = analysis(&app, an).ui.generation;
        send(&mut app, an, WindowMessage::Drag(Square::D2, Square::D4));
        assert!(analysis(&app, an).report.is_none());
        send(
            &mut app,
            an,
            WindowMessage::Report(stale, Ok(sample_report())),
        );
        assert!(analysis(&app, an).report.is_none());
        // A report row that does not fit the board is dropped instead of moving the board.
        let mut long = sample_report();
        for _ in 0..4 {
            long.moves.push(sample_review("1. e4", "d2d4"));
        }
        analysis_mut(&mut app, an).report = Some(long);
        let before = analysis(&app, an).game.fen();
        send(&mut app, an, WindowMessage::ReportMove(4));
        assert!(analysis(&app, an).report.is_none());
        assert!(analysis(&app, an).review.is_none());
        assert_eq!(analysis(&app, an).game.fen(), before);
        assert!(analysis(&app, an).ui.hint.is_none());
        assert!(analysis(&app, an).ui.notice.contains("no longer matches"));
    }

    #[test]
    fn position_hint_is_cleared_when_the_board_changes() {
        let mut app = App::default();
        let an = open(&mut app, WindowKind::Analysis);
        send(&mut app, an, WindowMessage::Drag(Square::E2, Square::E4));
        let generation = analysis(&app, an).ui.generation;
        send(
            &mut app,
            an,
            WindowMessage::Engine(
                generation,
                Ok(Analysis {
                    best_move: "e7e5".into(),
                    score: "0.30".into(),
                    depth: 8,
                }),
            ),
        );
        assert_eq!(
            analysis(&app, an).ui.hint.as_ref().unwrap().best_move,
            "e7e5"
        );
        // Analysis never auto-plays the engine's suggestion.
        assert_eq!(analysis(&app, an).game.moves(), ["e4"]);
        assert!(!analysis(&app, an).ui.busy);
        send(&mut app, an, WindowMessage::Drag(Square::E7, Square::E5));
        assert_eq!(analysis(&app, an).game.moves(), ["e4", "e5"]);
        assert!(analysis(&app, an).ui.hint.is_none());
    }

    #[test]
    fn opening_a_pgn_replaces_state_only_when_a_current_game_is_returned() {
        let mut app = App::default();
        let local = open(&mut app, WindowKind::Local);
        let sf = open(&mut app, WindowKind::Stockfish);
        send(&mut app, local, WindowMessage::Drag(Square::E2, Square::E4));
        play_mut(&mut app, local).flipped = true;
        play_mut(&mut app, local).ui.selected = Some(Square::D2);
        let generation = play(&app, local).ui.generation;
        // Cancelling the dialog leaves the game, selection and flags untouched.
        send(&mut app, local, WindowMessage::Opened(generation, Ok(None)));
        assert_eq!(play(&app, local).game.moves(), ["e4"]);
        assert_eq!(play(&app, local).ui.selected, Some(Square::D2));
        assert!(play(&app, local).flipped);
        assert!(!play(&app, local).ui.busy);
        // A result from an older generation (state changed while the dialog was open) is ignored.
        let loaded = Game::from_pgn(b"1. d4 d5 2. c4 *").unwrap();
        send(
            &mut app,
            local,
            WindowMessage::Opened(
                generation.wrapping_sub(1),
                Ok(Some(Box::new(loaded.clone()))),
            ),
        );
        assert_eq!(play(&app, local).game.moves(), ["e4"]);
        assert!(play(&app, local).ui.notice.contains("PGN not loaded"));
        // A current result replaces the active window's game only.
        send(
            &mut app,
            local,
            WindowMessage::Opened(generation, Ok(Some(Box::new(loaded)))),
        );
        assert_eq!(play(&app, local).game.moves(), ["d4", "d5", "c4"]);
        assert_eq!(play(&app, local).ui.selected, None);
        assert_eq!(play(&app, local).ui.notice, "PGN loaded");
        assert!(play(&app, sf).game.moves().is_empty());
        let generation = play(&app, local).ui.generation;
        send(
            &mut app,
            local,
            WindowMessage::Opened(generation, Err("broken".into())),
        );
        assert!(play(&app, local).ui.notice.contains("broken"));
        assert_eq!(play(&app, local).game.moves(), ["d4", "d5", "c4"]);
        // Save results carry the generation too: stale ones are ignored, current ones shown.
        send(
            &mut app,
            local,
            WindowMessage::Saved(generation.wrapping_sub(1), Ok(true)),
        );
        assert!(play(&app, local).ui.notice.contains("broken"));
        send(&mut app, local, WindowMessage::Saved(generation, Ok(true)));
        assert_eq!(play(&app, local).ui.notice, "PGN saved");
    }

    #[test]
    fn review_cursor_matches_the_board_and_move_list() {
        let mut app = App::default();
        let local = open(&mut app, WindowKind::Local);
        send(&mut app, local, WindowMessage::Drag(Square::E2, Square::E4));
        send(&mut app, local, WindowMessage::Drag(Square::E7, Square::E5));
        send(&mut app, local, WindowMessage::Drag(Square::G1, Square::F3));
        assert_eq!(play(&app, local).game.moves().len(), 3);
        send(&mut app, local, WindowMessage::Review(1));
        assert_eq!(play(&app, local).game.moves().len(), 1);
        assert_eq!(play(&app, local).full_game().moves().len(), 3);
        assert_eq!(play(&app, local).game.moves(), ["e4"]);
        assert_eq!(
            play(&app, local).full_game().numbered_moves(),
            ["1. e4", "1... e5", "2. Nf3"]
        );
        assert!(play(&app, local)
            .ui
            .notice
            .contains("Reviewing move 1 of 3"));
        // Board edits are ignored until the cursor returns to the latest move.
        send(&mut app, local, WindowMessage::Drag(Square::D2, Square::D4));
        assert_eq!(play(&app, local).game.moves(), ["e4"]);
        // The ">" button moves one ply forward in the full line.
        let next = (play(&app, local).game.moves().len() + 1)
            .min(play(&app, local).full_game().moves().len());
        send(&mut app, local, WindowMessage::Review(next));
        assert_eq!(play(&app, local).game.moves().len(), 2);
        assert_eq!(play(&app, local).game.moves(), ["e4", "e5"]);
        assert!(play(&app, local).review.is_some());
        let total = play(&app, local).full_game().moves().len();
        send(&mut app, local, WindowMessage::Review(total));
        assert_eq!(play(&app, local).game.moves().len(), 3);
        assert!(play(&app, local).review.is_none());
        assert_eq!(play(&app, local).game.moves(), ["e4", "e5", "Nf3"]);
    }

    #[test]
    fn draw_claim_is_refused_while_reviewing() {
        let mut app = App::default();
        let local = open(&mut app, WindowKind::Local);
        for mv in [
            "g1f3", "g8f6", "f3g1", "f6g8", "g1f3", "g8f6", "f3g1", "f6g8",
        ] {
            send(&mut app, local, WindowMessage::MoveTextChanged(mv.into()));
            send(&mut app, local, WindowMessage::SubmitMove);
        }
        assert_eq!(play(&app, local).game.moves().len(), 8);
        assert!(play(&app, local).game.can_claim_repetition());
        send(&mut app, local, WindowMessage::Review(0));
        send(&mut app, local, WindowMessage::ClaimRepetition);
        assert!(!play(&app, local).game.is_game_over());
        assert!(play(&app, local).game.moves().is_empty());
        assert!(play(&app, local).ui.notice.contains("Cannot claim a draw"));
        send(&mut app, local, WindowMessage::Review(8));
        assert!(play(&app, local).review.is_none());
        send(&mut app, local, WindowMessage::ClaimRepetition);
        assert!(play(&app, local).game.is_game_over());
        assert_eq!(play(&app, local).game.result(), "1/2-1/2");
        assert_eq!(
            play(&app, local).ui.notice,
            "Draw claimed by threefold repetition"
        );
    }

    #[test]
    fn pending_resign_is_scoped_to_its_own_window() {
        let mut app = App::default();
        let local = open(&mut app, WindowKind::Local);
        let sf = open(&mut app, WindowKind::Stockfish);
        send(&mut app, local, WindowMessage::Drag(Square::E2, Square::E4));
        send(&mut app, local, WindowMessage::RequestResign);
        assert_eq!(
            play(&app, local).ui.confirmation,
            Some(Confirmation::Resign(Side::Black))
        );
        assert_eq!(play(&app, sf).ui.confirmation, None);
        // Confirming in the other window does nothing; its own prompt is separate.
        send(&mut app, sf, WindowMessage::ConfirmResult);
        assert!(!play(&app, local).game.is_game_over());
        send(&mut app, sf, WindowMessage::RequestResign);
        assert_eq!(
            play(&app, sf).ui.confirmation,
            Some(Confirmation::Resign(Side::White))
        );
        assert_eq!(
            play(&app, local).ui.confirmation,
            Some(Confirmation::Resign(Side::Black))
        );
        send(&mut app, sf, WindowMessage::CancelResult);
        assert_eq!(play(&app, sf).ui.confirmation, None);
        assert_eq!(
            play(&app, local).ui.confirmation,
            Some(Confirmation::Resign(Side::Black))
        );
        send(&mut app, local, WindowMessage::ConfirmResult);
        assert!(play(&app, local).game.is_game_over());
        assert!(!play(&app, sf).game.is_game_over());
    }

    #[test]
    fn opening_an_archived_game_does_not_clobber_live_windows() {
        let mut app = App::default();
        let dir = temp_dir("archived");
        app.archive_dir = Some(dir.clone());
        let local = open(&mut app, WindowKind::Local);
        let sf = open(&mut app, WindowKind::Stockfish);
        send(&mut app, local, WindowMessage::Drag(Square::E2, Square::E4));
        send(&mut app, local, WindowMessage::RequestResign);
        send(&mut app, local, WindowMessage::ConfirmResult);
        assert_eq!(archive::load(&dir).unwrap().0.len(), 1);
        // A live Stockfish game with its own ongoing search exists alongside.
        send(&mut app, sf, WindowMessage::Drag(Square::E2, Square::E4));
        let live_fen = play(&app, sf).game.fen();
        assert!(play(&app, sf).ui.busy);
        let lib = open(&mut app, WindowKind::Library);
        assert_eq!(app.archive_entries.len(), 1);
        send(&mut app, lib, WindowMessage::OpenArchived(0));
        let an = app
            .window_id(WindowKind::Analysis)
            .expect("analysis window opened");
        assert_eq!(analysis(&app, an).game.result(), "1-0");
        assert_eq!(play(&app, sf).game.fen(), live_fen);
        assert!(
            play(&app, sf).ui.busy,
            "opening an archived game must not cancel the live search"
        );
        assert!(play(&app, local).game.is_game_over());
        assert_eq!(app.windows[&lib].kind(), WindowKind::Library);
        assert_eq!(archive::load(&dir).unwrap().0.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn library_tabs_and_settings_are_separate_from_board_windows() {
        let mut app = App::default();
        let sf = open(&mut app, WindowKind::Stockfish);
        let lib = open(&mut app, WindowKind::Library);
        play_mut(&mut app, sf).game.play_uci("e2e4").unwrap();
        let before = play(&app, sf).game.fen();
        assert_eq!(library_mut(&mut app, lib).tab, LibraryTab::History);
        send(
            &mut app,
            lib,
            WindowMessage::LibraryTab(LibraryTab::Settings),
        );
        assert_eq!(library_mut(&mut app, lib).tab, LibraryTab::Settings);
        for size in [
            Size::new(560.0, 480.0),
            Size::new(1000.0, 760.0),
            Size::new(1920.0, 1080.0),
        ] {
            let _ = app.layout(lib, size);
        }
        assert_eq!(play(&app, sf).game.fen(), before);
        // Board windows ignore Library messages and vice versa.
        send(&mut app, sf, WindowMessage::RequestResume(0));
        send(&mut app, lib, WindowMessage::Drag(Square::D2, Square::D4));
        assert_eq!(library_mut(&mut app, lib).pending_resume, None);
        assert_eq!(play(&app, sf).game.fen(), before);
        send(
            &mut app,
            lib,
            WindowMessage::LibraryTab(LibraryTab::History),
        );
        assert_eq!(library_mut(&mut app, lib).tab, LibraryTab::History);
        let _ = app.layout(lib, Size::new(1000.0, 760.0));
    }

    #[test]
    fn preferences_and_boards_are_shared_by_all_windows() {
        let mut app = App::default();
        let sf = open(&mut app, WindowKind::Stockfish);
        let local = open(&mut app, WindowKind::Local);
        let an = open(&mut app, WindowKind::Analysis);
        let lib = open(&mut app, WindowKind::Library);
        app.preferences.board = BoardTheme::Slate;
        app.preferences.pieces = PieceSet::Meridian;
        app.preferences.coordinates = true;
        for id in [sf, local, an] {
            let b = board(&app, id);
            assert_eq!(b.board_theme, BoardTheme::Slate);
            assert_eq!(b.pieces, PieceSet::Meridian);
            assert!(b.coordinates);
            for size in [Size::new(520.0, 500.0), Size::new(1200.0, 800.0)] {
                let _ = app.layout(id, size);
            }
        }
        let _ = app.layout(lib, Size::new(1000.0, 760.0));
    }

    #[test]
    fn titles_identify_each_window_and_unknown_ids_fall_back() {
        let mut app = App::default();
        let sf = open(&mut app, WindowKind::Stockfish);
        let local = open(&mut app, WindowKind::Local);
        let an = open(&mut app, WindowKind::Analysis);
        let lib = open(&mut app, WindowKind::Library);
        assert_eq!(app.title(sf), "Ferrum Chess — Play vs Stockfish");
        assert_eq!(app.title(local), "Ferrum Chess — Local game");
        assert_eq!(app.title(an), "Ferrum Chess — Analysis");
        assert_eq!(app.title(lib), "Ferrum Chess — Library");
        let unknown = window::Id::unique();
        assert_eq!(app.title(unknown), "Ferrum Chess");
        let _ = app.layout(unknown, Size::new(800.0, 600.0));
    }

    #[test]
    fn titles_show_live_state_of_each_window() {
        let mut app = App::default();
        let sf = open(&mut app, WindowKind::Stockfish);
        let local = open(&mut app, WindowKind::Local);
        let an = open(&mut app, WindowKind::Analysis);
        let lib = open(&mut app, WindowKind::Library);
        // Stockfish window: thinking, then idle after the engine replied.
        send(&mut app, sf, WindowMessage::Drag(Square::E2, Square::E4));
        assert_eq!(
            app.title(sf),
            "Ferrum Chess — Play vs Stockfish · Thinking…"
        );
        let generation = play(&app, sf).ui.generation;
        send(
            &mut app,
            sf,
            WindowMessage::Engine(
                generation,
                Ok(Analysis {
                    best_move: "e7e5".into(),
                    score: "0.10".into(),
                    depth: 4,
                }),
            ),
        );
        assert_eq!(app.title(sf), "Ferrum Chess — Play vs Stockfish");
        // Local window: review cursor, clock and game over.
        send(&mut app, local, WindowMessage::Drag(Square::E2, Square::E4));
        send(&mut app, local, WindowMessage::Drag(Square::E7, Square::E5));
        send(&mut app, local, WindowMessage::Drag(Square::G1, Square::F3));
        send(&mut app, local, WindowMessage::Review(1));
        assert_eq!(
            app.title(local),
            "Ferrum Chess — Local game · Reviewing 1/3"
        );
        send(&mut app, local, WindowMessage::Review(3));
        assert_eq!(app.title(local), "Ferrum Chess — Local game");
        send(
            &mut app,
            local,
            WindowMessage::ClockPreset(ClockPreset::ThreePlusTwo),
        );
        send(&mut app, local, WindowMessage::ClockToggle);
        assert_eq!(
            app.title(local),
            "Ferrum Chess — Local game · Clock running"
        );
        send(&mut app, local, WindowMessage::ClockToggle);
        assert_eq!(app.title(local), "Ferrum Chess — Local game");
        send(&mut app, local, WindowMessage::RequestResign);
        send(&mut app, local, WindowMessage::ConfirmResult);
        assert_eq!(
            app.title(local),
            "Ferrum Chess — Local game · Game over · 1-0"
        );
        // Analysis window: analyzing, incoming game prompt, review progress and review cursor.
        send(&mut app, an, WindowMessage::Drag(Square::E2, Square::E4));
        assert_eq!(app.title(an), "Ferrum Chess — Analysis · Analyzing…");
        let generation = analysis(&app, an).ui.generation;
        send(
            &mut app,
            an,
            WindowMessage::Engine(
                generation,
                Ok(Analysis {
                    best_move: "e7e5".into(),
                    score: "0.10".into(),
                    depth: 4,
                }),
            ),
        );
        assert_eq!(app.title(an), "Ferrum Chess — Analysis");
        send(&mut app, sf, WindowMessage::CopyToAnalysis);
        assert_eq!(app.title(an), "Ferrum Chess — Analysis · Incoming game");
        send(&mut app, an, WindowMessage::CancelResult);
        assert_eq!(app.title(an), "Ferrum Chess — Analysis");
        analysis_mut(&mut app, an).ui.report_progress = Some(Arc::new(AtomicUsize::new(2)));
        assert_eq!(
            app.title(an),
            "Ferrum Chess — Analysis · Reviewing game… 2/2"
        );
        analysis_mut(&mut app, an).ui.report_progress = None;
        send(&mut app, an, WindowMessage::Review(0));
        assert_eq!(app.title(an), "Ferrum Chess — Analysis · Reviewing 0/1");
        send(&mut app, an, WindowMessage::Review(1));
        // Library window: idle until a resume prompt is pending.
        assert_eq!(app.title(lib), "Ferrum Chess — Library");
        library_mut(&mut app, lib).pending_resume = Some(0);
        assert_eq!(app.title(lib), "Ferrum Chess — Library · Confirm resume");
        library_mut(&mut app, lib).pending_resume = None;
        assert_eq!(app.title(lib), "Ferrum Chess — Library");
    }

    #[test]
    fn boot_opens_only_the_stockfish_window_and_default_owns_no_windows() {
        let (app, _open_task) = App::boot();
        assert_eq!(app.windows.len(), 1);
        let sf = app.window_id(WindowKind::Stockfish).expect("main window");
        assert_eq!(play(&app, sf).kind, WindowKind::Stockfish);
        assert!(app.window_id(WindowKind::Local).is_none());
        assert!(app.window_id(WindowKind::Analysis).is_none());
        assert!(app.window_id(WindowKind::Library).is_none());
        assert!(!app.exit_requested);
        let _ = app.subscription();
        let _ = app.layout(sf, Size::new(1200.0, 800.0));
        // Default owns no windows; tests and boot add them explicitly.
        let empty = App::default();
        assert!(empty.windows.is_empty());
        let _ = empty.subscription();
        // Fresh window ids are unique per request without creating OS windows.
        assert_ne!(window::Id::unique(), window::Id::unique());
    }
}
