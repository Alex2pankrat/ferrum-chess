//! Single-window iced application with expressive in-app screens.
//!
//! One OS window hosts five destinations — Play vs Stockfish, Local game,
//! Analysis, Library (history) and Settings. Each board destination owns a persistent game session;
//! transient interaction state, the notice line and the single in-flight engine
//! task belong to the screen currently on display and are reset on navigation.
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
    window, Color, Element, Font, Length, Point, Rectangle, Renderer, Size, Subscription, Task,
    Theme,
};
use std::{
    fmt,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

const DEPTH_OPTIONS: [u32; 7] = [4, 6, 8, 10, 12, 14, 16];
const SYMBOL_FONT: Font = Font::with_name("Noto Sans Symbols 2");
const SYMBOL_FONT_BYTES: &[u8] = include_bytes!("../assets/NotoSansSymbols2-Regular.ttf");

pub fn run() -> iced::Result {
    iced::application(App::default, App::update, App::view)
        .title(App::title)
        .subscription(App::subscription)
        .theme(app_theme())
        .font(SYMBOL_FONT_BYTES)
        .window(window::Settings {
            size: Size::new(1200.0, 800.0),
            min_size: Some(Size::new(520.0, 500.0)),
            icon: window_icon(),
            ..window::Settings::default()
        })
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

fn window_icon() -> Option<window::Icon> {
    window::icon::from_rgba(
        include_bytes!("../assets/ferrum-icon.rgba").to_vec(),
        64,
        64,
    )
    .ok()
}

/// The five destinations of the single application window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Stockfish,
    Local,
    Analysis,
    Library,
    Settings,
}
impl Screen {
    #[cfg(test)]
    const ALL: [Screen; 5] = [
        Screen::Stockfish,
        Screen::Local,
        Screen::Analysis,
        Screen::Library,
        Screen::Settings,
    ];
    fn title(self) -> &'static str {
        match self {
            Self::Stockfish => "Play vs Stockfish",
            Self::Local => "Local game",
            Self::Analysis => "Analysis",
            Self::Library => "Library",
            Self::Settings => "Settings",
        }
    }
    /// Glyph from the bundled Noto Sans Symbols 2 font.
    fn symbol(self) -> &'static str {
        match self {
            Self::Stockfish => "♞",
            Self::Local => "♟",
            Self::Analysis => "♛",
            Self::Library => "▤",
            Self::Settings => "⌘",
        }
    }
    /// Restrained identity colour, used for the nav entry, hero badge, status
    /// pill, panel frame and active tabs of this screen.
    fn accent(self) -> Color {
        match self {
            Self::Stockfish => Color::from_rgb8(142, 181, 123),
            Self::Local => Color::from_rgb8(226, 182, 98),
            Self::Analysis => Color::from_rgb8(124, 172, 205),
            Self::Library => Color::from_rgb8(178, 162, 208),
            Self::Settings => Color::from_rgb8(226, 152, 164),
        }
    }
    fn is_play(self) -> bool {
        matches!(self, Self::Stockfish | Self::Local)
    }
    fn is_board(self) -> bool {
        matches!(self, Self::Stockfish | Self::Local | Self::Analysis)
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
    /// An incoming game would replace existing work in the Analysis screen.
    ReplaceAnalysis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelTab {
    Moves,
    Actions,
    Position,
}

/// An explicit copy from a Play screen waiting for confirmation in Analysis.
#[derive(Debug, Clone)]
struct PendingCopy {
    game: Game,
    flipped: bool,
}

/// Transient interaction state and the single in-flight task of the screen on
/// display. It is cleared whenever the screen changes.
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

/// Persistent game of one Play screen (Stockfish or Local). `game` is the
/// position on the board; while reviewing, `review` holds the full line.
#[derive(Debug)]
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

/// Persistent game of the Analysis screen.
#[derive(Debug)]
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
    /// True when replacing the board would discard analysis work.
    fn has_content(&self) -> bool {
        self.report.is_some()
            || self.review.is_some()
            || !self.game.moves().is_empty()
            || self.game.initial_fen() != Game::default().fen()
    }
}

#[derive(Debug, Clone)]
enum Message {
    // Screen switching.
    Navigate(Screen),
    // Board interaction on the screen on display.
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
    // Play screens.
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
    // Analysis screen.
    Analyze,
    AnalyzeGame,
    CancelAnalysis,
    ReportMove(usize),
    // Library screen.
    RequestResume(usize),
    CancelResume,
    ConfirmResume,
    OpenArchived(usize),
    // Asynchronous results, tagged with the generation of the screen that started them.
    Engine(u64, Result<Analysis, String>),
    Report(u64, Result<GameReport, String>),
    Open,
    Opened(u64, Result<Option<Box<Game>>, String>),
    Save,
    Saved(u64, Result<bool, String>),
    // Shared preferences, updates and the single timer.
    Tick,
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

/// The single application state: five in-app screens, one window.
struct App {
    screen: Screen,
    stockfish: PlaySession,
    local: PlaySession,
    analysis: AnalysisSession,
    // Transient state of the screen on display.
    ui: BoardUi,
    pending_replace: Option<PendingCopy>,
    // Library screen.
    pending_resume: Option<usize>,
    // Shared application-wide state.
    preferences: Preferences,
    /// Test hook: when set, appearance changes are written here instead of the
    /// real user configuration file.
    #[cfg(test)]
    preferences_file: Option<std::path::PathBuf>,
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
}
impl Default for App {
    fn default() -> Self {
        Self {
            screen: Screen::Stockfish,
            stockfish: PlaySession::default(),
            local: PlaySession::default(),
            analysis: AnalysisSession::default(),
            ui: BoardUi::default(),
            pending_replace: None,
            pending_resume: None,
            preferences: Preferences::load(),
            #[cfg(test)]
            preferences_file: None,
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
        }
    }
}

impl App {
    // ----- navigation and accessors: board, panel and title read the same state -----

    fn is_local(&self) -> bool {
        self.screen == Screen::Local
    }
    fn is_stockfish(&self) -> bool {
        self.screen == Screen::Stockfish
    }
    fn in_analysis(&self) -> bool {
        self.screen == Screen::Analysis
    }
    fn in_library(&self) -> bool {
        self.screen == Screen::Library
    }
    fn play(&self) -> &PlaySession {
        if self.screen == Screen::Local {
            &self.local
        } else {
            &self.stockfish
        }
    }
    fn play_mut(&mut self) -> &mut PlaySession {
        if self.screen == Screen::Local {
            &mut self.local
        } else {
            &mut self.stockfish
        }
    }
    /// The position currently shown on the board of the screen on display.
    fn game(&self) -> &Game {
        match self.screen {
            Screen::Analysis => &self.analysis.game,
            Screen::Local => &self.local.game,
            _ => &self.stockfish.game,
        }
    }
    /// The full line while an earlier ply is being reviewed.
    fn review(&self) -> Option<&Game> {
        match self.screen {
            Screen::Analysis => self.analysis.review.as_ref(),
            Screen::Local => self.local.review.as_ref(),
            _ => self.stockfish.review.as_ref(),
        }
    }
    fn full_game(&self) -> &Game {
        self.review().unwrap_or_else(|| self.game())
    }
    fn depth(&self) -> u32 {
        match self.screen {
            Screen::Analysis => self.analysis.depth,
            Screen::Local => self.local.depth,
            _ => self.stockfish.depth,
        }
    }
    fn flipped(&self) -> bool {
        match self.screen {
            Screen::Analysis => self.analysis.flipped,
            Screen::Local => self.local.flipped,
            _ => self.stockfish.flipped,
        }
    }
    fn current_ply(&self) -> usize {
        self.game().moves().len()
    }
    fn total_plies(&self) -> usize {
        self.full_game().moves().len()
    }
    fn game_and_review_mut(&mut self) -> (&mut Game, &mut Option<Game>) {
        match self.screen {
            Screen::Analysis => (&mut self.analysis.game, &mut self.analysis.review),
            Screen::Local => (&mut self.local.game, &mut self.local.review),
            _ => (&mut self.stockfish.game, &mut self.stockfish.review),
        }
    }
    /// Drop transient interaction state and any pending incoming game. A fresh
    /// generation makes results of already-cancelled tasks stale.
    fn invalidate(&mut self) {
        self.ui.invalidate();
        self.pending_replace = None;
    }
    fn replace_pending(&self) -> bool {
        self.ui.confirmation == Some(Confirmation::ReplaceAnalysis)
    }
    /// Short live status shown in the hero pill and the window title.
    fn live_status(&self) -> Option<String> {
        match self.screen {
            Screen::Stockfish | Screen::Local => {
                if self.ui.busy {
                    Some("Thinking…".into())
                } else if let Some(full) = self.review() {
                    Some(format!(
                        "Reviewing {}/{}",
                        self.current_ply(),
                        full.moves().len()
                    ))
                } else if self.game().is_game_over() {
                    Some(format!("Game over · {}", self.game().result()))
                } else if self.local.clock.running_side().is_some() {
                    Some("Clock running".into())
                } else {
                    None
                }
            }
            Screen::Analysis => {
                if self.replace_pending() {
                    Some("Incoming game".into())
                } else if let Some(progress) = &self.ui.report_progress {
                    Some(format!(
                        "Reviewing game… {}/{}",
                        progress.load(Ordering::Relaxed),
                        self.total_plies() + 1
                    ))
                } else if self.ui.busy {
                    Some("Analyzing…".into())
                } else if let Some(full) = self.review() {
                    Some(format!(
                        "Reviewing {}/{}",
                        self.current_ply(),
                        full.moves().len()
                    ))
                } else if self.game().is_game_over() {
                    Some(format!("Game over · {}", self.game().result()))
                } else {
                    None
                }
            }
            Screen::Library => self.pending_resume.map(|_| "Confirm resume".to_owned()),
            Screen::Settings => {
                if self.update_checking {
                    Some("Checking for updates…".into())
                } else {
                    match &self.update_status {
                        Some(Ok(UpdateStatus::Available(version))) => {
                            Some(format!("Update {version} available"))
                        }
                        Some(Ok(UpdateStatus::Current(_))) => Some("Up to date".into()),
                        Some(Err(_)) => Some("Update check failed".into()),
                        None => None,
                    }
                }
            }
        }
    }
    fn title(&self) -> String {
        match self.live_status() {
            Some(status) => format!("Ferrum Chess — {} · {status}", self.screen.title()),
            None => format!("Ferrum Chess — {}", self.screen.title()),
        }
    }

    // ----- screen transitions -----

    /// Switch to another in-app screen. Pausing, cancelling and clearing happen
    /// here so no per-move state or background task leaks between screens.
    fn show_screen(&mut self, screen: Screen) -> Task<Message> {
        if screen == self.screen {
            return Task::none();
        }
        self.local.clock.pause();
        self.invalidate();
        self.pending_resume = None;
        self.screen = screen;
        self.ui.panel_tab = PanelTab::Moves;
        match screen {
            Screen::Stockfish | Screen::Local => self.enter_play(),
            Screen::Analysis => {
                self.enter_analysis();
                Task::none()
            }
            Screen::Library => {
                self.reload_library();
                Task::none()
            }
            Screen::Settings => Task::none(),
        }
    }
    /// Entering a Play screen: resume the engine if it is its turn, otherwise
    /// state whose move it is.
    fn enter_play(&mut self) -> Task<Message> {
        if self.play().is_reviewing() {
            let total = self.total_plies();
            self.ui.notice = format!(
                "Reviewing move {} of {total} — return to the latest move to play",
                self.current_ply()
            );
            return Task::none();
        }
        let task = self.maybe_search();
        if !self.ui.busy && !self.game().is_game_over() {
            self.ui.notice = format!("{:?} to move", self.game().position.side_to_move());
        }
        task
    }
    fn enter_analysis(&mut self) {
        self.ui.notice = if self.analysis.is_reviewing() {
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
    /// Switch from a Play screen to Analysis with a copy of the current line.
    fn deliver_copy_to_analysis(&mut self, game: Game, flipped: bool) -> Task<Message> {
        let task = self.show_screen(Screen::Analysis);
        if self.analysis.has_content() || self.pending_replace.is_some() {
            self.pending_replace = Some(PendingCopy { game, flipped });
            self.ui.confirmation = Some(Confirmation::ReplaceAnalysis);
            self.ui.notice = "Incoming game from Play — waiting for your decision".into();
        } else {
            self.apply_copy_to_analysis(game, flipped);
        }
        task
    }
    fn apply_copy_to_analysis(&mut self, game: Game, flipped: bool) {
        self.invalidate();
        self.analysis.game = game;
        self.analysis.review = None;
        self.analysis.report = None;
        self.analysis.flipped = flipped;
        self.ui.notice =
            "Game copied from Play — this screen is independent from your Play games".into();
    }
    /// Load a saved session into its own Play screen and switch to it.
    fn resume_into_play(&mut self, session: Session) -> Task<Message> {
        let screen = match session.mode {
            SessionMode::Stockfish => Screen::Stockfish,
            SessionMode::Local => Screen::Local,
        };
        self.local.clock.pause();
        self.invalidate();
        self.pending_resume = None;
        self.screen = screen;
        self.ui.panel_tab = PanelTab::Moves;
        let target = if screen == Screen::Local {
            &mut self.local
        } else {
            &mut self.stockfish
        };
        target.game = session.game;
        target.review = None;
        target.player = Player::from_side(session.player);
        target.flipped = session.flipped;
        target.depth = session.depth;
        target.clock = Clock::default();
        target.last_archived_pgn = None;
        self.ui.notice = "Session restored; clock is off".into();
        self.maybe_search()
    }
    /// Open an archived game in the Analysis screen without touching Play games.
    fn show_archived_in_analysis(&mut self, game: Game) -> Task<Message> {
        self.local.clock.pause();
        self.invalidate();
        self.pending_resume = None;
        self.screen = Screen::Analysis;
        self.ui.panel_tab = PanelTab::Moves;
        self.analysis.game = game;
        self.analysis.review = None;
        self.analysis.report = None;
        self.ui.notice = "Archived game loaded for analysis".into();
        Task::none()
    }

    // ----- local clock (Local game screen only) -----

    fn sync_clock(&mut self) {
        if !self.is_local() {
            return;
        }
        if self.local.is_reviewing() || self.local.game.is_game_over() {
            self.local.clock.pause();
            return;
        }
        if let Some(side) = self.local.clock.sync(Instant::now()) {
            if self.local.game.flag(side).is_ok() {
                self.invalidate();
                self.ui.notice = format!(
                    "{side:?} ran out of time. Result: {}",
                    self.local.game.result()
                );
            }
        }
    }
    fn clock_allows_move(&self) -> bool {
        !self.is_local()
            || !self.local.clock.enabled()
            || self.local.clock.running_side() == Some(self.local.game.position.side_to_move())
    }
    fn clock_after_move(&mut self, moved: Side) {
        if self.is_local() {
            self.local.clock.completed_move(moved, Instant::now());
            if self.local.game.is_game_over() {
                self.local.clock.pause();
            }
        }
    }

    // ----- engine and game review tasks -----

    fn search(&mut self) -> Task<Message> {
        if !self.screen.is_board() || self.is_local() {
            return Task::none();
        }
        if self.game().is_game_over() {
            self.ui.notice = format!("Game over: {}", self.game().result());
            return Task::none();
        }
        let fen = self.game().initial_fen();
        let moves = self.game().uci_moves();
        let depth = self.depth();
        let generation = self.ui.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.ui.busy = true;
        self.ui.notice = if self.in_analysis() {
            "Analyzing position…".into()
        } else {
            "Stockfish is thinking…".into()
        };
        self.ui.search_cancel = Some(Arc::clone(&cancel));
        Task::perform(
            worker(move || engine::analyze_history_with_cancel(fen, moves, depth, cancel)),
            move |result| Message::Engine(generation, result.and_then(std::convert::identity)),
        )
    }
    fn maybe_search(&mut self) -> Task<Message> {
        if !self.screen.is_board() {
            return Task::none();
        }
        if self.game().is_game_over() {
            self.ui.notice = format!("Game over: {}", self.game().result());
            return Task::none();
        }
        if self.in_analysis() {
            return self.search();
        }
        if self.is_stockfish() {
            let session = &self.stockfish;
            if session.review.is_none()
                && session.game.position.side_to_move() != session.player.side()
            {
                return self.search();
            }
        }
        Task::none()
    }
    fn analyze_game(&mut self) -> Task<Message> {
        if !self.in_analysis() {
            return Task::none();
        }
        if self.ui.busy || self.ui.pending_promotion.is_some() || self.ui.confirmation.is_some() {
            self.ui.notice =
                "Finish the current move or wait for the engine before reviewing the game".into();
            return Task::none();
        }
        let game = self.analysis.full_game().clone();
        if game.moves().is_empty() {
            self.ui.notice = "Play or load a game before analyzing it".into();
            return Task::none();
        }
        self.invalidate();
        self.analysis.report = None;
        self.ui.busy = true;
        self.ui.notice = "Analyzing every position with Stockfish…".into();
        let generation = self.ui.generation;
        let depth = self.analysis.depth;
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicUsize::new(0));
        self.ui.search_cancel = Some(Arc::clone(&cancel));
        self.ui.report_progress = Some(Arc::clone(&progress));
        Task::perform(
            worker(move || report::analyze_game_with_cancel(&game, depth, cancel, progress)),
            move |result| Message::Report(generation, result.and_then(std::convert::identity)),
        )
    }

    // ----- board operations shared by the board screens -----

    fn move_piece(&mut self, from: Square, to: Square) -> Task<Message> {
        if self.ui.busy
            || !self.clock_allows_move()
            || self.ui.pending_promotion.is_some()
            || self.ui.confirmation.is_some()
            || self.game().is_game_over()
            || self.review().is_some()
            || (self.is_stockfish()
                && self.game().position.side_to_move() != self.stockfish.player.side())
        {
            return Task::none();
        }
        let promotes = self.game().position.piece_on(from) == Some(Role::Pawn)
            && (to.to_string().ends_with('8') || to.to_string().ends_with('1'))
            && self.game().legal_targets(from).contains(&to);
        if promotes {
            self.ui.pending_promotion = Some((from, to));
            self.ui.notice = "Choose a piece for your pawn".into();
            return Task::none();
        }
        self.finish_move(from, to, Role::Queen)
    }
    fn finish_move(&mut self, from: Square, to: Square, promotion: Role) -> Task<Message> {
        if self.in_analysis() {
            if self.analysis.game.is_game_over() {
                self.ui.notice = format!("Game over: {}", self.analysis.game.result());
                return Task::none();
            }
            return match self.analysis.game.play(from, to, promotion) {
                Ok(()) => {
                    self.analysis.review = None;
                    self.analysis.report = None;
                    self.invalidate();
                    self.ui.notice =
                        format!("{:?} to move", self.analysis.game.position.side_to_move());
                    self.maybe_search()
                }
                Err(_) => {
                    self.ui.selected = (self.analysis.game.position.color_on(to)
                        == Some(self.analysis.game.position.side_to_move()))
                    .then_some(to);
                    Task::none()
                }
            };
        }
        let was_over = self.play().game.is_game_over();
        self.sync_clock();
        if !was_over && self.play().game.is_game_over() {
            // The clock flagged during sync_clock, which already reported the result.
            return Task::none();
        }
        if self.play().game.is_game_over() || !self.clock_allows_move() {
            self.ui.notice = "Start the clock before moving".into();
            return Task::none();
        }
        let moved = self.play().game.position.side_to_move();
        match self.play_mut().game.play(from, to, promotion) {
            Ok(()) => {
                self.clock_after_move(moved);
                self.play_mut().review = None;
                self.invalidate();
                self.ui.notice = format!("{:?} to move", self.play().game.position.side_to_move());
                self.maybe_search()
            }
            Err(_) => {
                self.ui.selected = (self.play().game.position.color_on(to)
                    == Some(self.play().game.position.side_to_move()))
                .then_some(to);
                Task::none()
            }
        }
    }
    /// Move the board cursor to `ply` of the full line on the current screen.
    fn review_ply(&mut self, ply: usize) -> bool {
        if !self.screen.is_board() {
            return false;
        }
        self.local.clock.pause();
        let full_game = self.full_game().clone();
        let Some(position) = full_game.at_ply(ply) else {
            return false;
        };
        let total = full_game.moves().len();
        self.invalidate();
        let (game, review) = self.game_and_review_mut();
        *game = position;
        *review = (ply < total).then_some(full_game);
        self.ui.notice = if ply < total {
            format!("Reviewing move {ply} of {total} — return to the latest move to play")
        } else {
            "Latest position".into()
        };
        true
    }

    // ----- archiving, history listings and shared settings -----

    fn archive_finished(&mut self) {
        if !self.screen.is_play() {
            return;
        }
        let is_local = self.screen == Screen::Local;
        let play = if is_local {
            &mut self.local
        } else {
            &mut self.stockfish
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
        let mode = if is_local { "Local" } else { "Stockfish" };
        match archive::save(&dir, &play.game, mode) {
            Ok(()) => {
                play.last_archived_pgn = Some(pgn);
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
    /// Refresh the Library lists and dismiss a stale resume prompt.
    fn reload_library(&mut self) {
        self.reload_archive();
        self.reload_sessions();
        self.pending_resume = None;
    }
    fn save_preferences(&mut self) {
        #[cfg(test)]
        if let Some(path) = &self.preferences_file {
            self.settings_error = self.preferences.save_to_path(path).err();
            return;
        }
        self.settings_error = self.preferences.save().err();
    }
    fn tick(&mut self) {
        // Clock charging and archiving happen in update() around every message,
        // including this periodic Tick that keeps the UI refreshed.
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.ui.cancel_tasks();
    }
}
impl App {
    fn subscription(&self) -> Subscription<Message> {
        let ticking = (self.screen == Screen::Local && self.local.clock.running_side().is_some())
            || (self.screen == Screen::Analysis && self.ui.report_progress.is_some());
        if ticking {
            iced::time::every(Duration::from_millis(200)).map(|_| Message::Tick)
        } else {
            Subscription::none()
        }
    }
    fn view(&self) -> Element<'_, Message> {
        responsive(move |size| self.layout(size)).into()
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
            Message::Navigate(screen) => return self.show_screen(screen),
            Message::Tick => self.tick(),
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
            Message::CheckUpdates => {
                if self.update_checking {
                    return Task::none();
                }
                self.update_checking = true;
                self.update_status = None;
                return Task::perform(worker(updates::check), |result| {
                    Message::UpdateChecked(result.and_then(std::convert::identity))
                });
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
            Message::RequestResume(index) => {
                if self.in_library() && index < self.session_entries.len() {
                    self.pending_resume = Some(index);
                }
            }
            Message::CancelResume => {
                if self.in_library() {
                    self.pending_resume = None;
                }
            }
            Message::ConfirmResume => {
                if !self.in_library() {
                    return Task::none();
                }
                let Some(entry) = self
                    .pending_resume
                    .take()
                    .and_then(|index| self.session_entries.get(index).cloned())
                else {
                    return Task::none();
                };
                return self.resume_into_play(entry.session);
            }
            Message::OpenArchived(index) => {
                if !self.in_library() {
                    return Task::none();
                }
                let Some(entry) = self.archive_entries.get(index).cloned() else {
                    return Task::none();
                };
                match Game::from_pgn(entry.pgn.as_bytes()) {
                    Ok(game) => {
                        self.pending_resume = None;
                        return self.show_archived_in_analysis(game);
                    }
                    Err(error) => {
                        self.history_warning = Some(format!("Cannot open saved game: {error}"));
                    }
                }
            }
            Message::Engine(generation, result) => return self.on_engine(generation, result),
            Message::Report(generation, result) => return self.on_report(generation, result),
            Message::Opened(generation, result) => return self.on_opened(generation, result),
            Message::Saved(generation, result) => return self.on_saved(generation, result),
            other => {
                return match self.screen {
                    Screen::Stockfish | Screen::Local => self.handle_play(other),
                    Screen::Analysis => self.handle_analysis(other),
                    Screen::Library | Screen::Settings => Task::none(),
                };
            }
        }
        Task::none()
    }

    // ----- engine / review / file results: only accepted by the screen that asked -----

    fn on_engine(&mut self, generation: u64, result: Result<Analysis, String>) -> Task<Message> {
        if generation != self.ui.generation
            || !matches!(self.screen, Screen::Stockfish | Screen::Analysis)
        {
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
                    && self.stockfish.review.is_none()
                    && self.stockfish.game.position.side_to_move() != self.stockfish.player.side()
                {
                    self.ui.hint = None;
                    if let Err(error) = self.stockfish.game.play_uci(&analysis.best_move) {
                        self.ui.notice = error;
                    } else if self.stockfish.game.is_game_over() {
                        self.ui.notice = format!("Game over: {}", self.stockfish.game.result());
                    }
                } else {
                    // Analysis draws the engine's suggestion as an arrow; never auto-plays it.
                    self.ui.hint = Some(analysis);
                }
            }
            Err(error) => self.ui.notice = error,
        }
        Task::none()
    }
    fn on_report(&mut self, generation: u64, result: Result<GameReport, String>) -> Task<Message> {
        if generation != self.ui.generation || !self.in_analysis() {
            return Task::none();
        }
        self.ui.busy = false;
        self.ui.search_cancel = None;
        self.ui.report_progress = None;
        match result {
            Ok(report) => {
                self.ui.notice = format!("Game review complete: {} moves", report.moves.len());
                self.analysis.report = Some(report);
            }
            Err(error) => self.ui.notice = error,
        }
        Task::none()
    }
    fn on_opened(
        &mut self,
        generation: u64,
        result: Result<Option<Box<Game>>, String>,
    ) -> Task<Message> {
        if !self.screen.is_board() {
            return Task::none();
        }
        if generation != self.ui.generation {
            if matches!(result, Ok(Some(_))) {
                self.ui.notice =
                    "Position changed while the dialog was open; PGN not loaded".into();
            }
            return Task::none();
        }
        match result {
            Ok(Some(game)) => {
                self.invalidate();
                if self.in_analysis() {
                    self.analysis.game = *game;
                    self.analysis.review = None;
                    self.analysis.report = None;
                } else {
                    let play = self.play_mut();
                    play.clock.reset();
                    play.game = *game;
                    play.review = None;
                    play.last_archived_pgn = None;
                }
                self.ui.notice = "PGN loaded".into();
                return self.maybe_search();
            }
            Ok(None) => {}
            Err(error) => self.ui.notice = format!("Cannot open PGN: {error}"),
        }
        Task::none()
    }
    fn on_saved(&mut self, generation: u64, result: Result<bool, String>) -> Task<Message> {
        if generation != self.ui.generation || !self.screen.is_board() {
            return Task::none();
        }
        match result {
            Ok(true) => self.ui.notice = "PGN saved".into(),
            Ok(false) => {}
            Err(error) => self.ui.notice = format!("Cannot save PGN: {error}"),
        }
        Task::none()
    }

    // ----- Play vs Stockfish / Local game screen -----

    fn handle_play(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Click(square) => {
                if self.ui.busy
                    || !self.clock_allows_move()
                    || self.ui.pending_promotion.is_some()
                    || self.ui.confirmation.is_some()
                    || self.play().game.is_game_over()
                    || self.play().review.is_some()
                    || (self.is_stockfish()
                        && self.play().game.position.side_to_move() != self.stockfish.player.side())
                {
                    return Task::none();
                }
                if let Some(from) = self.ui.selected.filter(|from| *from != square) {
                    return self.move_piece(from, square);
                }
                self.ui.selected = (self.play().game.position.color_on(square)
                    == Some(self.play().game.position.side_to_move()))
                .then_some(square);
            }
            Message::Drag(from, to) => return self.move_piece(from, to),
            Message::Promote(promotion) => {
                if let Some((from, to)) = self.ui.pending_promotion.take() {
                    return self.finish_move(from, to, promotion.role());
                }
            }
            Message::CancelPromotion => {
                self.ui.pending_promotion = None;
                self.ui.selected = None;
                self.ui.notice = "Promotion cancelled".into();
            }
            Message::Panel(tab) => self.ui.panel_tab = tab,
            Message::Player(player) => {
                if !self.is_stockfish() || self.stockfish.player == player {
                    // Re-selecting the current side is not a request to reset the game.
                    return Task::none();
                }
                if !self.stockfish.is_unstarted() {
                    self.ui.notice = "Start a new game before changing sides".into();
                    return Task::none();
                }
                self.invalidate();
                self.stockfish.player = player;
                self.stockfish.flipped = player == Player::Black;
                self.stockfish.game = Game::default();
                self.stockfish.review = None;
                self.stockfish.clock.reset();
                self.stockfish.last_archived_pgn = None;
                self.ui.notice = format!("New game — you play {player}");
                return self.maybe_search();
            }
            Message::Depth(depth) => {
                // Engine depth is only editable in the Stockfish screen player settings.
                if self.is_local() || !(1..=32).contains(&depth) || self.depth() == depth {
                    return Task::none();
                }
                self.stockfish.depth = depth;
                // Restart a running search at the new depth; keep interaction state.
                self.ui.cancel_tasks();
                return self.maybe_search();
            }
            Message::CopyToAnalysis => {
                if self.ui.pending_promotion.is_some() || self.ui.confirmation.is_some() {
                    self.ui.notice = "Finish the current prompt before copying to Analysis".into();
                    return Task::none();
                }
                let game = self.play().full_game().clone();
                let flipped = self.play().flipped;
                return self.deliver_copy_to_analysis(game, flipped);
            }
            Message::SaveSession => {
                let play = self.play();
                let session = Session {
                    game: play.full_game().clone(),
                    mode: if self.is_local() {
                        SessionMode::Local
                    } else {
                        SessionMode::Stockfish
                    },
                    player: if self.is_local() {
                        Side::White
                    } else {
                        play.player.side()
                    },
                    flipped: play.flipped,
                    depth: play.depth,
                };
                let result = self
                    .session_dir
                    .as_ref()
                    .ok_or_else(|| "Session directory is unavailable".to_owned())
                    .and_then(|dir| session::save(dir, &session));
                match result {
                    Ok(()) => {
                        self.session_warning = None;
                        self.ui.notice =
                            "Progress saved locally. Clock times are not saved.".into();
                    }
                    Err(error) => {
                        self.session_warning = Some(error.clone());
                        self.ui.notice = error;
                    }
                }
            }
            Message::MoveTextChanged(value) => self.ui.move_input = value,
            Message::SubmitMove => {
                if self.ui.busy
                    || !self.clock_allows_move()
                    || self.ui.pending_promotion.is_some()
                    || self.ui.confirmation.is_some()
                    || self.play().review.is_some()
                    || self.play().game.is_game_over()
                    || (self.is_stockfish()
                        && self.play().game.position.side_to_move() != self.stockfish.player.side())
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
                    if input.len() == 4 && self.play().game.legal_targets(from).contains(&to) {
                        self.ui.move_input.clear();
                        return self.move_piece(from, to);
                    }
                    if input.len() == 5 {
                        let was_over = self.play().game.is_game_over();
                        self.sync_clock();
                        if !was_over && self.play().game.is_game_over() {
                            return Task::none();
                        }
                        if self.play().game.is_game_over() || !self.clock_allows_move() {
                            self.ui.notice = "Start the clock before moving".into();
                            return Task::none();
                        }
                        let moved = self.play().game.position.side_to_move();
                        match self.play_mut().game.play_uci(&input) {
                            Ok(()) => {
                                self.clock_after_move(moved);
                                self.ui.move_input.clear();
                                self.play_mut().review = None;
                                self.invalidate();
                                self.ui.notice = format!(
                                    "{:?} to move",
                                    self.play().game.position.side_to_move()
                                );
                                return self.maybe_search();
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
            Message::FenChanged(value) => self.ui.fen_input = value,
            Message::LoadFen => match Game::from_fen(&self.ui.fen_input) {
                Ok(game) => {
                    self.invalidate();
                    let play = self.play_mut();
                    play.clock.reset();
                    play.game = game;
                    play.review = None;
                    play.last_archived_pgn = None;
                    self.ui.notice = "FEN loaded as a new game".into();
                    return self.maybe_search();
                }
                Err(error) => self.ui.notice = error,
            },
            Message::CopyFen => {
                self.ui.notice = "Position FEN copied".into();
                return iced::clipboard::write(self.game().fen());
            }
            Message::RequestResign | Message::RequestDraw => {
                if self.ui.busy
                    || self.ui.pending_promotion.is_some()
                    || self.ui.confirmation.is_some()
                    || self.play().review.is_some()
                    || self.play().game.is_game_over()
                {
                    self.ui.notice = "Cannot end the game right now".into();
                } else if matches!(message, Message::RequestDraw) {
                    if self.is_local() {
                        self.ui.confirmation = Some(Confirmation::AgreeDraw);
                    }
                } else {
                    let side = if self.is_stockfish() {
                        self.stockfish.player.side()
                    } else {
                        self.play().game.position.side_to_move()
                    };
                    self.ui.confirmation = Some(Confirmation::Resign(side));
                }
            }
            Message::CancelResult => self.ui.confirmation = None,
            Message::ConfirmResult => {
                let Some(action) = self.ui.confirmation.take() else {
                    return Task::none();
                };
                let result = match action {
                    Confirmation::Resign(side) => self.play_mut().game.resign(side),
                    Confirmation::AgreeDraw => self.play_mut().game.agree_draw(),
                    Confirmation::ReplaceAnalysis => return Task::none(),
                };
                match result {
                    Ok(()) => {
                        self.local.clock.pause();
                        self.invalidate();
                        self.ui.notice = format!("Game over: {}", self.play().game.result());
                    }
                    Err(error) => self.ui.notice = error,
                }
            }
            Message::ClaimRepetition => {
                if self.ui.busy
                    || self.ui.pending_promotion.is_some()
                    || self.ui.confirmation.is_some()
                    || self.play().review.is_some()
                {
                    self.ui.notice = "Cannot claim a draw right now".into();
                } else {
                    match self.play_mut().game.claim_repetition() {
                        Ok(()) => {
                            self.local.clock.pause();
                            self.invalidate();
                            self.ui.notice = "Draw claimed by threefold repetition".into();
                        }
                        Err(error) => self.ui.notice = error,
                    }
                }
            }
            Message::ClockPreset(preset) => {
                if self.is_local() {
                    self.local.clock = Clock::new(preset);
                    self.ui.notice = "Clock reset; press Start clock to play".into();
                }
            }
            Message::ClockToggle => {
                if self.is_local() {
                    if self.local.clock.running_side().is_some() {
                        self.local.clock.pause();
                        self.ui.notice = "Clock paused".into();
                    } else if self.local.review.is_none()
                        && !self.local.game.is_game_over()
                        && !self.ui.busy
                        && self
                            .local
                            .clock
                            .start(self.local.game.position.side_to_move(), Instant::now())
                    {
                        self.ui.notice = "Clock running".into();
                    }
                }
            }
            Message::Review(ply) => {
                if self.review_ply(ply) && self.review().is_none() {
                    return self.maybe_search();
                }
            }
            Message::Flip => self.play_mut().flipped = !self.play().flipped,
            Message::New => {
                self.invalidate();
                let play = self.play_mut();
                play.game = Game::default();
                play.review = None;
                play.clock.reset();
                play.last_archived_pgn = None;
                self.ui.notice = "New game".into();
                return self.maybe_search();
            }
            Message::Reset => {
                self.invalidate();
                let play = self.play_mut();
                play.game.reset();
                play.review = None;
                play.clock.reset();
                play.last_archived_pgn = None;
                self.ui.notice = "Position restarted".into();
                return self.maybe_search();
            }
            Message::Undo => {
                if self.play().review.is_some() {
                    let target = self.play().game.moves().len().saturating_sub(1);
                    if self.review_ply(target) && self.review().is_none() {
                        return self.maybe_search();
                    }
                    return Task::none();
                }
                self.invalidate();
                let had_adjudication = self.play().game.has_adjudication();
                self.local.clock.pause();
                self.play_mut().clock.reset();
                self.play_mut().last_archived_pgn = None;
                if self.play_mut().game.undo()
                    && !had_adjudication
                    && self.is_stockfish()
                    && self.play().game.position.side_to_move() != self.stockfish.player.side()
                {
                    self.play_mut().game.undo();
                }
                self.ui.notice = "Move undone".into();
                return self.maybe_search();
            }
            Message::Open => {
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
                        Message::Opened(generation, result.and_then(std::convert::identity))
                    },
                );
            }
            Message::Save => {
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
                        Message::Saved(generation, result.and_then(std::convert::identity))
                    },
                );
            }
            _ => {}
        }
        Task::none()
    }

    // ----- Analysis screen -----

    fn handle_analysis(&mut self, message: Message) -> Task<Message> {
        // A pending incoming game is a prompt like any other: the board waits
        // for Replace or Cancel before anything can change the analysis line.
        if self.replace_pending()
            && !matches!(
                message,
                Message::ConfirmResult
                    | Message::CancelResult
                    | Message::Panel(_)
                    | Message::Flip
                    | Message::MoveTextChanged(_)
                    | Message::FenChanged(_)
                    | Message::CopyFen
            )
        {
            self.ui.notice = "Confirm or cancel the incoming game first".into();
            return Task::none();
        }
        match message {
            Message::Click(square) => {
                if self.ui.busy
                    || self.ui.pending_promotion.is_some()
                    || self.ui.confirmation.is_some()
                    || self.analysis.game.is_game_over()
                    || self.analysis.review.is_some()
                {
                    return Task::none();
                }
                if let Some(from) = self.ui.selected.filter(|from| *from != square) {
                    return self.move_piece(from, square);
                }
                self.ui.selected = (self.analysis.game.position.color_on(square)
                    == Some(self.analysis.game.position.side_to_move()))
                .then_some(square);
            }
            Message::Drag(from, to) => return self.move_piece(from, to),
            Message::Promote(promotion) => {
                if let Some((from, to)) = self.ui.pending_promotion.take() {
                    return self.finish_move(from, to, promotion.role());
                }
            }
            Message::CancelPromotion => {
                self.ui.pending_promotion = None;
                self.ui.selected = None;
                self.ui.notice = "Promotion cancelled".into();
            }
            Message::Panel(tab) => self.ui.panel_tab = tab,
            Message::Flip => self.analysis.flipped = !self.analysis.flipped,
            Message::Depth(depth) => {
                if !(1..=32).contains(&depth) || self.analysis.depth == depth {
                    return Task::none();
                }
                self.analysis.depth = depth;
                // A review computed at another depth no longer describes this screen.
                self.analysis.report = None;
                self.ui.cancel_tasks();
                return self.maybe_search();
            }
            Message::Analyze => {
                self.invalidate();
                return self.search();
            }
            Message::AnalyzeGame => return self.analyze_game(),
            Message::CancelAnalysis => {
                self.invalidate();
                self.ui.notice = "Analysis cancelled".into();
            }
            Message::ReportMove(index) => {
                let Some(entry) = self
                    .analysis
                    .report
                    .as_ref()
                    .and_then(|report| report.moves.get(index))
                    .cloned()
                else {
                    return Task::none();
                };
                if index > self.analysis.full_game().moves().len() {
                    // Defensive: a review that does not fit the line on the board is stale.
                    self.analysis.report = None;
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
            Message::Review(ply) => {
                if self.review_ply(ply) && self.review().is_none() {
                    return self.maybe_search();
                }
            }
            Message::New => {
                self.invalidate();
                self.analysis.game = Game::default();
                self.analysis.review = None;
                self.analysis.report = None;
                self.ui.notice = "New game".into();
                return self.maybe_search();
            }
            Message::Reset => {
                self.invalidate();
                self.analysis.game.reset();
                self.analysis.review = None;
                self.analysis.report = None;
                self.ui.notice = "Position restarted".into();
                return self.maybe_search();
            }
            Message::Undo => {
                if self.analysis.review.is_some() {
                    let target = self.analysis.game.moves().len().saturating_sub(1);
                    if self.review_ply(target) && self.review().is_none() {
                        return self.maybe_search();
                    }
                    return Task::none();
                }
                self.invalidate();
                self.analysis.report = None;
                self.analysis.game.undo();
                self.ui.notice = "Move undone".into();
                return self.maybe_search();
            }
            Message::MoveTextChanged(value) => self.ui.move_input = value,
            Message::SubmitMove => {
                if self.ui.busy
                    || self.ui.pending_promotion.is_some()
                    || self.ui.confirmation.is_some()
                    || self.analysis.review.is_some()
                    || self.analysis.game.is_game_over()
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
                    if input.len() == 4 && self.analysis.game.legal_targets(from).contains(&to) {
                        self.ui.move_input.clear();
                        return self.move_piece(from, to);
                    }
                    if input.len() == 5 {
                        match self.analysis.game.play_uci(&input) {
                            Ok(()) => {
                                self.ui.move_input.clear();
                                self.analysis.review = None;
                                self.analysis.report = None;
                                self.invalidate();
                                self.ui.notice = format!(
                                    "{:?} to move",
                                    self.analysis.game.position.side_to_move()
                                );
                                return self.maybe_search();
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
            Message::FenChanged(value) => self.ui.fen_input = value,
            Message::LoadFen => match Game::from_fen(&self.ui.fen_input) {
                Ok(game) => {
                    self.invalidate();
                    self.analysis.game = game;
                    self.analysis.review = None;
                    self.analysis.report = None;
                    self.ui.notice = "FEN loaded as a new game".into();
                    return self.maybe_search();
                }
                Err(error) => self.ui.notice = error,
            },
            Message::CopyFen => {
                self.ui.notice = "Position FEN copied".into();
                return iced::clipboard::write(self.analysis.game.fen());
            }
            Message::ConfirmResult => {
                if let Some(Confirmation::ReplaceAnalysis) = self.ui.confirmation.take() {
                    if let Some(pending) = self.pending_replace.take() {
                        self.apply_copy_to_analysis(pending.game, pending.flipped);
                    }
                }
            }
            Message::CancelResult => {
                self.ui.confirmation = None;
                self.pending_replace = None;
            }
            Message::Open => {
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
                        Message::Opened(generation, result.and_then(std::convert::identity))
                    },
                );
            }
            Message::Save => {
                let pgn = self.analysis.full_game().to_pgn();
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
                        Message::Saved(generation, result.and_then(std::convert::identity))
                    },
                );
            }
            _ => {}
        }
        Task::none()
    }
}
// ----- visual language: shared palette helpers and screen accents -----

fn mix(a: Color, b: Color, t: f32) -> Color {
    Color {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: 1.0,
    }
}
fn with_alpha(color: Color, alpha: f32) -> Color {
    Color { a: alpha, ..color }
}
/// Dark text colour placed on a filled accent surface.
fn on_accent() -> Color {
    Color::from_rgb8(15, 22, 19)
}
/// Tint used for secondary text on dark cards and inactive nav labels.
fn soft_text() -> Color {
    Color::from_rgb8(214, 221, 215)
}

/// Filled accent when active; ghost button tinted by the screen accent otherwise.
fn screen_button_style(
    _theme: &Theme,
    status: button::Status,
    accent: Color,
    active: bool,
) -> button::Style {
    if active {
        let background = match status {
            button::Status::Hovered => mix(accent, Color::WHITE, 0.14),
            button::Status::Pressed => mix(accent, Color::BLACK, 0.10),
            _ => accent,
        };
        button::Style {
            background: Some(background.into()),
            text_color: on_accent(),
            border: iced::border::rounded(9).width(1).color(background),
            ..button::Style::default()
        }
    } else {
        let (background, border): (Option<iced::Background>, Color) = match status {
            button::Status::Hovered => (
                Some(with_alpha(accent, 0.16).into()),
                with_alpha(accent, 0.65),
            ),
            button::Status::Pressed => (Some(with_alpha(accent, 0.26).into()), accent),
            button::Status::Disabled => (None, Color::from_rgb8(44, 54, 52)),
            button::Status::Active => (None, Color::from_rgb8(44, 54, 52)),
        };
        button::Style {
            background,
            text_color: soft_text(),
            border: iced::border::rounded(9).width(1).color(border),
            ..button::Style::default()
        }
    }
}

fn hero_style(accent: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(Color::from_rgb8(25, 32, 32).into()),
        border: iced::border::rounded(12)
            .width(1)
            .color(with_alpha(accent, 0.42)),
        ..container::Style::default()
    }
}

fn badge_style(accent: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(accent.into()),
        border: iced::border::rounded(10),
        ..container::Style::default()
    }
}

fn pill_style(accent: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(with_alpha(accent, 0.14).into()),
        border: iced::border::rounded(14)
            .width(1)
            .color(with_alpha(accent, 0.55)),
        ..container::Style::default()
    }
}

fn panel_style(accent: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(Color::from_rgb8(26, 33, 33).into()),
        border: iced::border::rounded(12)
            .width(1)
            .color(with_alpha(accent, 0.30)),
        ..container::Style::default()
    }
}

fn prompt_style(accent: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme| container::Style {
        background: Some(with_alpha(accent, 0.10).into()),
        border: iced::border::rounded(9)
            .width(1)
            .color(with_alpha(accent, 0.60)),
        ..container::Style::default()
    }
}

fn board_size(size: Size, compact: bool) -> f32 {
    if compact {
        (size.width - 48.0).min((size.height - 220.0).max(220.0))
    } else {
        (size.width - 434.0).min(size.height - 232.0)
    }
    .max(80.0)
}

impl App {
    /// One-line description of the active screen, shown under its title.
    fn screen_purpose(&self) -> String {
        match self.screen {
            Screen::Stockfish => format!(
                "Engine opponent · depth {} · you play {}",
                self.stockfish.depth, self.stockfish.player
            ),
            Screen::Local => {
                if self.local.clock.enabled() {
                    format!(
                        "Two players, one board · clock {}",
                        self.local.clock.preset()
                    )
                } else {
                    "Two players, one board · no clock".into()
                }
            }
            Screen::Analysis => {
                "Sandbox board and game review — your Play games stay untouched".into()
            }
            Screen::Library => "Completed games and saved sessions on this device".into(),
            Screen::Settings => {
                "Appearance, coordinates and update checks — applied on every screen".into()
            }
        }
    }
    /// Text of the status pill in the hero strip.
    fn pill_text(&self) -> String {
        match self.screen {
            Screen::Library => self
                .pending_resume
                .map(|_| "Confirm resume".to_owned())
                .unwrap_or_else(|| "History".to_owned()),
            Screen::Settings => self.live_status().unwrap_or_else(|| "Settings".to_owned()),
            Screen::Analysis if self.live_status().is_none() && self.analysis.report.is_some() => {
                "Review ready".into()
            }
            _ => self.live_status().unwrap_or_else(|| "Ready".into()),
        }
    }

    // ----- shared chrome: app bar, identity hero, panel pieces -----

    fn app_bar(&self, compact: bool) -> Element<'static, Message> {
        let padding = if compact { [6, 8] } else { [7, 11] };
        let entry = |screen: Screen| -> Element<'static, Message> {
            let active = self.screen == screen;
            let accent = screen.accent();
            let symbol_color = if active { on_accent() } else { accent };
            let label_color = if active { on_accent() } else { soft_text() };
            button(
                row![
                    text(screen.symbol())
                        .font(SYMBOL_FONT)
                        .size(15)
                        .color(symbol_color),
                    text(screen.title()).size(13).color(label_color),
                ]
                .spacing(7)
                .align_y(iced::Alignment::Center),
            )
            .on_press(Message::Navigate(screen))
            .style(move |theme, status| screen_button_style(theme, status, accent, active))
            .padding(padding)
            .into()
        };
        if compact {
            // Two rows keep all five destinations legible on narrow windows.
            column![
                row![
                    entry(Screen::Stockfish),
                    entry(Screen::Local),
                    entry(Screen::Analysis)
                ]
                .spacing(5),
                row![entry(Screen::Library), entry(Screen::Settings)].spacing(5),
            ]
            .spacing(5)
            .into()
        } else {
            row![
                column![
                    text("FERRUM").size(19),
                    text("CHESS STUDIO").size(10).color(muted())
                ]
                .width(Length::Fill),
                entry(Screen::Stockfish),
                entry(Screen::Local),
                entry(Screen::Analysis),
                entry(Screen::Library),
                entry(Screen::Settings),
            ]
            .spacing(5)
            .align_y(iced::Alignment::Center)
            .into()
        }
    }

    fn hero(&self) -> Element<'_, Message> {
        let screen = self.screen;
        let accent = screen.accent();
        container(
            row![
                container(
                    text(screen.symbol())
                        .font(SYMBOL_FONT)
                        .size(24)
                        .color(on_accent())
                )
                .center_x(Length::Fixed(44.0))
                .center_y(Length::Fixed(44.0))
                .style(badge_style(accent)),
                column![
                    text(screen.title()).size(21),
                    text(self.screen_purpose()).size(12.5).color(muted()),
                ]
                .spacing(3)
                .width(Length::Fill),
                container(
                    text(self.pill_text())
                        .size(11.5)
                        .color(mix(accent, Color::WHITE, 0.22))
                )
                .padding([5, 11])
                .style(pill_style(accent)),
            ]
            .spacing(14)
            .align_y(iced::Alignment::Center),
        )
        .padding([10, 14])
        .width(Length::Fill)
        .style(hero_style(accent))
        .into()
    }

    /// Filled button in the active screen's accent colour.
    fn accent_action(&self, label: &'static str, message: Message) -> Element<'static, Message> {
        let accent = self.screen.accent();
        button(text(label).size(13.5).color(on_accent()))
            .on_press(message)
            .style(move |theme, status| screen_button_style(theme, status, accent, true))
            .padding([6, 13])
            .into()
    }

    fn panel_tab_button(&self, label: &'static str, tab: PanelTab) -> Element<'static, Message> {
        let active = self.ui.panel_tab == tab;
        let accent = self.screen.accent();
        button(
            text(label)
                .size(13)
                .color(if active { on_accent() } else { soft_text() }),
        )
        .on_press(Message::Panel(tab))
        .style(move |theme, status| screen_button_style(theme, status, accent, active))
        .padding([6, 11])
        .into()
    }

    /// Panel header: the screen's symbol and title in its accent colour, so the
    /// right-hand panel reads as part of the screen rather than a shared sidebar.
    fn panel_head(&self) -> Element<'static, Message> {
        let screen = self.screen;
        let accent = screen.accent();
        row![
            text(screen.symbol())
                .font(SYMBOL_FONT)
                .size(15)
                .color(accent),
            text(screen.title()).size(13).color(accent),
        ]
        .spacing(7)
        .align_y(iced::Alignment::Center)
        .into()
    }

    fn notice_card(&self) -> Element<'_, Message> {
        container(text(&self.ui.notice).size(12.5))
            .padding([9, 11])
            .width(Length::Fill)
            .style(card_style)
            .into()
    }

    /// Board canvas (with the promotion overlay) and the two player rows.
    fn board_with_players(
        &self,
        board_size: f32,
        top_role: (&'static str, Color),
        bottom_role: (&'static str, Color),
    ) -> Element<'_, Message> {
        let top_side = if self.flipped() {
            Side::White
        } else {
            Side::Black
        };
        let bottom_side = !top_side;
        let board = Canvas::new(Board::new(
            self.game(),
            &self.ui,
            self.flipped(),
            &self.preferences,
        ))
        .width(board_size)
        .height(board_size);
        let board: Element<'_, Message> = if self.ui.pending_promotion.is_some() {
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
        let row_for = |side: Side, (role, color): (&'static str, Color)| {
            row![
                text(format!("{side:?}")).size(15),
                text("  ·  ").color(muted()),
                text(role).size(13).color(color),
                iced::widget::space().width(Length::Fill),
                text(
                    if self.screen == Screen::Local && self.local.clock.enabled() {
                        self.local.clock.formatted(side)
                    } else {
                        String::new()
                    }
                )
                .size(18),
            ]
            .width(Length::Fill)
            .align_y(iced::Alignment::Center)
        };
        column![
            row_for(top_side, top_role),
            board,
            row_for(bottom_side, bottom_role)
        ]
        .spacing(8)
        .width(board_size)
        .into()
    }

    fn move_list(&self, current_ply: usize) -> Element<'_, Message> {
        let moves = self.full_game().numbered_moves();
        if moves.is_empty() {
            text("Moves will appear here.")
                .size(13)
                .color(muted())
                .into()
        } else {
            column(moves.into_iter().enumerate().map(|(i, label)| {
                button(text(label).size(13.5).width(Length::Fill))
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
        }
    }

    fn position_tab(&self) -> Element<'_, Message> {
        column![
            text("ENTER A MOVE").size(11).color(muted()),
            row![
                text_input("e2e4", &self.ui.move_input)
                    .on_input(Message::MoveTextChanged)
                    .on_submit(Message::SubmitMove)
                    .width(Length::Fill),
                button("Move")
                    .on_press(Message::SubmitMove)
                    .style(button::secondary)
            ]
            .spacing(6),
            text("POSITION FEN").size(11).color(muted()),
            text_input("Paste FEN", &self.ui.fen_input)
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
        .into()
    }

    /// Frame the screen content: board + accented panel side by side, or a
    /// single scrolling column on small windows.
    fn frame<'a>(
        &self,
        board_area: Element<'a, Message>,
        panel: Element<'a, Message>,
        compact: bool,
    ) -> Element<'a, Message> {
        if compact {
            scrollable(column![container(board_area).center_x(Length::Fill), panel].spacing(14))
                .height(Length::Fill)
                .into()
        } else {
            row![
                container(board_area)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .width(Length::Fill)
                    .height(Length::Fill),
                panel
            ]
            .spacing(18)
            .height(Length::Fill)
            .into()
        }
    }

    fn board_panel<'a>(
        &'a self,
        accent: Color,
        tabs: Element<'a, Message>,
        extra: Option<Element<'a, Message>>,
        body: Element<'a, Message>,
        compact: bool,
    ) -> Element<'a, Message> {
        let mut content = column![self.panel_head(), tabs, self.notice_card()].spacing(10);
        if let Some(extra) = extra {
            content = content.push(extra);
        }
        content = content.push(body);
        container(content.width(Length::Fill).height(if compact {
            Length::Shrink
        } else {
            Length::Fill
        }))
        .padding(14)
        .width(if compact {
            Length::Fill
        } else {
            Length::Fixed(340.0)
        })
        .height(if compact {
            Length::Shrink
        } else {
            Length::Fill
        })
        .style(panel_style(accent))
        .into()
    }

    // ----- top-level layout -----

    fn layout(&self, size: Size) -> Element<'_, Message> {
        let compact = size.width < 980.0 || size.height < 720.0;
        let header = self.app_bar(compact);
        let hero = self.hero();
        let content: Element<'_, Message> = match self.screen {
            Screen::Stockfish | Screen::Local => self.play_body(size, compact),
            Screen::Analysis => self.analysis_body(size, compact),
            Screen::Library => self.library_history(),
            Screen::Settings => self.settings_body(size, compact),
        };
        container(
            column![header, hero, content]
                .spacing(12)
                .height(Length::Fill),
        )
        .padding(18)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    // ----- Play vs Stockfish / Local game screen -----

    fn play_body(&self, size: Size, compact: bool) -> Element<'_, Message> {
        let accent = self.screen.accent();
        let is_local = self.is_local();
        let top = if self.flipped() {
            Side::White
        } else {
            Side::Black
        };
        let role = |side: Side| -> (&'static str, Color) {
            if is_local {
                ("Local player", accent)
            } else if self.stockfish.player.side() == side {
                ("You", accent)
            } else {
                ("Stockfish", accent)
            }
        };
        let board_area = self.board_with_players(board_size(size, compact), role(top), role(!top));

        let current_ply = self.play().game.moves().len();
        let total_moves = self.play().full_game().moves().len();
        let tabs = row![
            self.panel_tab_button("Moves", PanelTab::Moves),
            self.panel_tab_button("Game", PanelTab::Actions),
            self.panel_tab_button("Position", PanelTab::Position),
        ]
        .spacing(5);
        let body: Element<'_, Message> = match self.ui.panel_tab {
            PanelTab::Moves => {
                let list = self.move_list(current_ply);
                let move_height = if compact {
                    Length::Fixed(150.0)
                } else {
                    Length::Fill
                };
                column![
                    row![
                        self.accent_action("New", Message::New),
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
                    container(scrollable(list).height(move_height))
                        .padding(8)
                        .width(Length::Fill)
                        .height(move_height)
                        .style(card_style),
                    row![
                        button("Copy game to Analysis")
                            .on_press(Message::CopyToAnalysis)
                            .style(button::secondary),
                        button("Save progress")
                            .on_press(Message::SaveSession)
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
                let confirmation = self
                    .ui
                    .confirmation
                    .filter(|c| !matches!(c, Confirmation::ReplaceAnalysis));
                let result_controls: Element<'_, Message> = if let Some(confirmation) = confirmation
                {
                    let label = match confirmation {
                        Confirmation::Resign(side) => format!("Confirm {side:?} resigns?"),
                        Confirmation::AgreeDraw => "Confirm both players agree to a draw?".into(),
                        Confirmation::ReplaceAnalysis => unreachable!(),
                    };
                    container(
                        column![
                            text(label).size(13),
                            row![
                                self.accent_action("Confirm", Message::ConfirmResult),
                                button("Cancel")
                                    .on_press(Message::CancelResult)
                                    .style(button::secondary),
                            ]
                            .spacing(6)
                        ]
                        .spacing(8),
                    )
                    .padding(10)
                    .width(Length::Fill)
                    .style(prompt_style(accent))
                    .into()
                } else if self.play().review.is_some() {
                    text("Return to the latest move to play.")
                        .size(12)
                        .color(muted())
                        .into()
                } else {
                    let mut controls = iced::widget::Column::new().spacing(6);
                    if !self.play().game.is_game_over() {
                        controls = controls.push(
                            button("Resign")
                                .on_press(Message::RequestResign)
                                .style(button::secondary),
                        );
                    }
                    if is_local && !self.play().game.is_game_over() {
                        controls = controls.push(
                            button("Agree draw")
                                .on_press(Message::RequestDraw)
                                .style(button::secondary),
                        );
                    }
                    if self.play().game.can_claim_repetition() {
                        controls = controls.push(
                            button("Claim threefold draw")
                                .on_press(Message::ClaimRepetition)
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
                                Some(self.local.clock.preset()),
                                Message::ClockPreset
                            )
                            .width(Length::Fill),
                            button(if self.local.clock.running_side().is_some() {
                                "Pause"
                            } else {
                                "Start"
                            })
                            .on_press(Message::ClockToggle)
                            .style(button::secondary)
                        ]
                        .spacing(6),
                        text("Switching screens pauses the clock. Changing the preset or undoing resets both clocks.")
                            .size(11)
                            .color(muted())
                    ]
                    .spacing(6)
                    .into()
                } else {
                    let mut section = iced::widget::Column::new().spacing(6);
                    section = section.push(text("PLAY AS").size(11).color(muted()));
                    if self.stockfish.is_unstarted() {
                        section = section.push(
                            pick_list(
                                [Player::White, Player::Black],
                                Some(self.stockfish.player),
                                Message::Player,
                            )
                            .width(Length::Fill),
                        );
                    } else {
                        section = section.push(
                            text(format!(
                                "You play {} · press New to change sides",
                                self.stockfish.player
                            ))
                            .size(12),
                        );
                    }
                    section = section
                        .push(text("ENGINE DEPTH").size(11).color(muted()))
                        .push(
                            pick_list(DEPTH_OPTIONS, Some(self.stockfish.depth), Message::Depth)
                                .width(Length::Fill),
                        );
                    section.into()
                };
                column![clock_or_engine, result_controls].spacing(10).into()
            }
            PanelTab::Position => self.position_tab(),
        };
        let panel = self.board_panel(accent, tabs.into(), None, body, compact);
        self.frame(board_area, panel, compact)
    }

    // ----- Analysis screen -----

    fn analysis_body(&self, size: Size, compact: bool) -> Element<'_, Message> {
        let accent = self.screen.accent();
        let board_area = self.board_with_players(
            board_size(size, compact),
            ("Analysis", accent),
            ("Analysis", accent),
        );
        let current_ply = self.analysis.game.moves().len();
        let total_moves = self.analysis.full_game().moves().len();
        let tabs = row![
            self.panel_tab_button("Moves", PanelTab::Moves),
            self.panel_tab_button("Review", PanelTab::Actions),
            self.panel_tab_button("Position", PanelTab::Position),
        ]
        .spacing(5);
        let replace_prompt: Element<'_, Message> = if self.replace_pending() {
            container(
                column![
                    text("Replace the Analysis board with the incoming game?").size(13.5),
                    text("The current analysis line and game review will be discarded.")
                        .size(11.5)
                        .color(muted()),
                    row![
                        self.accent_action("Replace", Message::ConfirmResult),
                        button("Cancel")
                            .on_press(Message::CancelResult)
                            .style(button::secondary),
                    ]
                    .spacing(6)
                ]
                .spacing(6),
            )
            .padding(10)
            .width(Length::Fill)
            .style(prompt_style(accent))
            .into()
        } else {
            iced::widget::space().height(0).into()
        };
        let body: Element<'_, Message> = match self.ui.panel_tab {
            PanelTab::Moves => {
                let list = self.move_list(current_ply);
                let move_height = if compact {
                    Length::Fixed(150.0)
                } else {
                    Length::Fill
                };
                column![
                    row![
                        self.accent_action("New", Message::New),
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
                    container(scrollable(list).height(move_height))
                        .padding(8)
                        .width(Length::Fill)
                        .height(move_height)
                        .style(card_style),
                    button("Analyze position")
                        .on_press(Message::Analyze)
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
                    if let Some(progress) = &self.ui.report_progress {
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
            PanelTab::Position => self.position_tab(),
        };
        let panel = self.board_panel(accent, tabs.into(), Some(replace_prompt), body, compact);
        self.frame(board_area, panel, compact)
    }

    // ----- Library screen (History only, no board) -----

    fn library_history(&self) -> Element<'_, Message> {
        let mut entries = iced::widget::Column::new()
            .spacing(8)
            .push(text("Saved sessions").size(18));
        if self.session_entries.is_empty() {
            entries = entries.push(
                text("No saved unfinished games. Use Save progress in a Play screen.")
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
                            text("Resume  →").size(13).color(accent()),
                        ]
                        .align_y(iced::Alignment::Center),
                    )
                    .on_press(Message::RequestResume(index))
                    .style(list_row_style)
                    .padding([12, 16])
                    .width(Length::Fill),
                );
            }
        }
        entries = entries.push(text("Completed games").size(18));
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
                            text("Open in analysis  →").size(13).color(accent()),
                        ]
                        .align_y(iced::Alignment::Center),
                    )
                    .on_press(Message::OpenArchived(i))
                    .style(list_row_style)
                    .padding([12, 16])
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
                    text(format!(
                        "Only the {target} screen is changed; the clock is off after resuming."
                    ))
                    .size(12)
                    .color(muted()),
                    row![
                        self.accent_action("Resume game", Message::ConfirmResume),
                        button("Cancel")
                            .on_press(Message::CancelResume)
                            .style(button::secondary),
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
                .size(13.5)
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

    // ----- Settings screen (appearance, updates; no board) -----

    fn settings_body(&self, size: Size, compact: bool) -> Element<'_, Message> {
        let accent = Screen::Settings.accent();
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
            .push(text("Updates").size(19))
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
        let preview_size = (size.width - 140.0).clamp(160.0, 208.0);
        let preview = Canvas::new(AppearancePreview {
            preferences: &self.preferences,
        })
        .width(preview_size)
        .height(preview_size);
        let appearance = column![
            text("Appearance").size(19),
            text("Preview · starting position · applies to every screen")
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
                    .unwrap_or("Settings are stored on this device and shared by all screens.")
            )
            .size(12)
            .color(muted()),
        ]
        .spacing(11);
        let appearance = container(appearance)
            .padding(18)
            .width(Length::Fill)
            .style(panel_style(accent));
        let updates = container(updates)
            .padding(18)
            .width(Length::Fill)
            .style(panel_style(accent));
        let cards: Element<'_, Message> = if compact {
            column![appearance, updates].spacing(14).into()
        } else {
            row![appearance, updates].spacing(14).into()
        };
        scrollable(column![cards].spacing(0))
            .height(Length::Fill)
            .into()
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

/// Read-only view of the board of the active screen, used by the canvas
/// program. The board draws from the same state the hero strip and panel show.
struct Board<'a> {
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
    fn new(game: &'a Game, ui: &'a BoardUi, flipped: bool, preferences: &'a Preferences) -> Self {
        Self {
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

    fn show(app: &mut App, screen: Screen) {
        let _ = app.update(Message::Navigate(screen));
        assert_eq!(app.screen, screen);
    }
    fn send(app: &mut App, message: Message) {
        let _ = app.update(message);
    }
    fn board(app: &App) -> Board<'_> {
        Board::new(app.game(), &app.ui, app.flipped(), &app.preferences)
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

    fn hint(best_move: &str) -> Analysis {
        Analysis {
            best_move: best_move.into(),
            score: "0.25".into(),
            depth: 8,
        }
    }

    // ----- F1/F2 invariants, now on in-app screens of one window -----

    #[test]
    fn board_coordinates_follow_player_orientation() {
        let mut app = App::default();
        let b = board(&app);
        assert_eq!(b.square(Point::new(0.0, 0.0), 512.0), Some(Square::A8));
        assert_eq!(b.square(Point::new(511.0, 511.0), 512.0), Some(Square::H1));
        assert_eq!(b.square(Point::new(512.0, 0.0), 512.0), None);
        assert_eq!(b.square(Point::new(-1.0, 0.0), 512.0), None);
        for size in [80.0, 300.0, 512.0, 900.0] {
            for square in [Square::A1, Square::E4, Square::H8] {
                assert_eq!(b.square(b.center(square, size), size), Some(square));
            }
        }
        app.stockfish.flipped = true;
        let b = board(&app);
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
        app.stockfish.game.play_uci("e2e4").unwrap();
        let fen = app.stockfish.game.fen();
        send(&mut app, Message::Flip);
        assert!(app.stockfish.flipped);
        assert_eq!(app.stockfish.player, Player::White);
        assert_eq!(app.stockfish.game.fen(), fen);
        // Flipping one screen does not touch the other sessions.
        assert!(!app.local.flipped);
        assert!(!app.analysis.flipped);
        send(&mut app, Message::Flip);
        assert!(!app.stockfish.flipped);
        show(&mut app, Screen::Analysis);
        send(&mut app, Message::Flip);
        assert!(app.analysis.flipped);
        assert!(!app.stockfish.flipped);
        assert!(!app.local.flipped);
    }

    #[test]
    fn appearance_preview_uses_initial_position_and_current_preferences() {
        let mut app = App::default();
        app.stockfish.game.play_uci("e2e4").unwrap();
        let before = app.stockfish.game.fen();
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
        assert_eq!(app.stockfish.game.fen(), before);
        // The board drawn in the window uses the same shared preferences.
        let b = board(&app);
        assert_eq!(b.board_theme, BoardTheme::Walnut);
        assert_eq!(b.pieces, PieceSet::Meridian);
        assert!(!b.coordinates);
    }

    #[test]
    fn saved_session_requires_confirmation_and_restores_game_settings() {
        let mut app = App::default();
        let dir = temp_dir("session");
        app.session_dir = Some(dir.clone());
        show(&mut app, Screen::Local);
        app.local.game.play_uci("e2e4").unwrap();
        app.local.depth = 6;
        app.local.flipped = true;
        let saved_fen = app.local.game.fen();
        send(&mut app, Message::SaveSession);
        app.local.game.play_uci("e7e5").unwrap();
        let current_fen = app.local.game.fen();
        show(&mut app, Screen::Library);
        assert_eq!(app.session_entries.len(), 1);
        send(&mut app, Message::RequestResume(0));
        assert_eq!(app.pending_resume, Some(0));
        send(&mut app, Message::CancelResume);
        assert_eq!(app.pending_resume, None);
        assert_eq!(app.screen, Screen::Library);
        assert_eq!(app.local.game.fen(), current_fen);
        send(&mut app, Message::RequestResume(0));
        send(&mut app, Message::ConfirmResume);
        assert_eq!(app.screen, Screen::Local);
        assert_eq!(app.pending_resume, None);
        assert_eq!(app.local.game.fen(), saved_fen);
        assert_eq!(app.local.depth, 6);
        assert!(app.local.flipped);
        assert!(!app.local.clock.enabled());
        assert_eq!(app.ui.notice, "Session restored; clock is off");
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
        app.stockfish.game =
            Game::from_pgn(b"[FEN \"7k/P7/5K2/8/8/8/8/8 w - - 0 1\"]\n\n*").unwrap();
        let before = app.stockfish.game.fen();
        send(&mut app, Message::Drag(Square::A7, Square::A8));
        assert_eq!(app.ui.pending_promotion, Some((Square::A7, Square::A8)));
        assert_eq!(app.stockfish.game.fen(), before);
        send(&mut app, Message::Click(Square::F6));
        assert_eq!(app.stockfish.game.fen(), before);
        send(&mut app, Message::CancelPromotion);
        assert_eq!(app.ui.pending_promotion, None);
        assert_eq!(app.ui.selected, None);
        send(&mut app, Message::Drag(Square::A7, Square::A8));
        send(&mut app, Message::Promote(Promotion::Knight));
        assert_eq!(
            app.stockfish.game.position.piece_on(Square::A8),
            Some(Role::Knight)
        );
        assert_eq!(app.ui.pending_promotion, None);
    }

    #[test]
    fn text_move_validates_and_plays() {
        let mut app = App::default();
        send(&mut app, Message::MoveTextChanged("bad".into()));
        send(&mut app, Message::SubmitMove);
        assert_eq!(app.stockfish.game.fen(), Game::default().fen());
        assert!(app.ui.notice.contains("Enter a move"));
        send(&mut app, Message::MoveTextChanged("e2e4".into()));
        send(&mut app, Message::SubmitMove);
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        assert!(app.ui.move_input.is_empty());
        assert!(app.ui.busy);
    }

    #[test]
    fn canvas_drag_emits_click_and_drag_at_scaled_coordinates() {
        use iced::widget::canvas::Program;
        let app = App::default();
        let board = board(&app);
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
        assert!(matches!(published, Message::Click(Square::E2)));
        let motion = canvas::Event::Mouse(mouse::Event::CursorMoved { position: to });
        let _ = board.update(&mut state, &motion, bounds, cursor(to));
        assert!(state.dragging);
        let release = canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        let action = board
            .update(&mut state, &release, bounds, cursor(to))
            .unwrap();
        let published = action.into_inner().0.unwrap();
        assert!(matches!(published, Message::Drag(Square::E2, Square::E4)));
        assert!(!state.dragging);
        assert!(state.pressed.is_none());
    }

    #[test]
    fn game_review_does_not_interrupt_a_live_engine_move() {
        // On a Play screen, a game-review message is ignored outright.
        let mut app = App::default();
        app.stockfish.game.play_uci("e2e4").unwrap();
        app.ui.busy = true;
        let cancel = Arc::new(AtomicBool::new(false));
        app.ui.search_cancel = Some(Arc::clone(&cancel));
        let generation = app.ui.generation;
        send(&mut app, Message::AnalyzeGame);
        assert!(app.ui.busy);
        assert_eq!(app.ui.generation, generation);
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(app.analysis.report.is_none());
        // On the Analysis screen, a busy engine task blocks starting a game review.
        show(&mut app, Screen::Analysis);
        assert!(!app.ui.busy);
        assert!(cancel.load(Ordering::Relaxed));
        app.analysis.game.play_uci("e2e4").unwrap();
        let generation = app.ui.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        app.ui.busy = true;
        app.ui.search_cancel = Some(Arc::clone(&cancel));
        send(&mut app, Message::AnalyzeGame);
        assert!(app.ui.busy);
        assert_eq!(app.ui.generation, generation);
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(app.analysis.report.is_none());
        assert!(app.ui.notice.contains("wait for the engine"));
    }

    #[test]
    fn game_report_review_and_cancellation_keep_position_safe() {
        let mut app = App::default();
        show(&mut app, Screen::Analysis);
        app.analysis.game.play_uci("e2e4").unwrap();
        app.analysis.game.play_uci("e7e5").unwrap();
        let final_fen = app.analysis.game.fen();
        app.analysis.report = Some(sample_report());
        send(&mut app, Message::ReportMove(0));
        assert_eq!(app.analysis.game.fen(), Game::default().fen());
        assert_eq!(app.ui.hint.as_ref().unwrap().best_move, "d2d4");
        assert!(app.analysis.report.is_some());
        assert!(app.analysis.review.is_some());
        send(&mut app, Message::Review(2));
        assert_eq!(app.analysis.game.fen(), final_fen);
        assert!(app.analysis.review.is_none());
        // Returning to the latest ply in Analysis starts a fresh position search.
        assert!(app.ui.busy);
        let cancel = Arc::new(AtomicBool::new(false));
        app.ui.search_cancel = Some(Arc::clone(&cancel));
        app.ui.report_progress = Some(Arc::new(AtomicUsize::new(1)));
        send(&mut app, Message::CancelAnalysis);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(app.ui.report_progress.is_none());
        assert!(!app.ui.busy);
        assert!(app.ui.hint.is_none());
        send(&mut app, Message::New);
        assert!(app.analysis.report.is_none());
        assert_eq!(app.analysis.game.fen(), Game::default().fen());
        assert!(app.analysis.game.moves().is_empty());
    }

    #[test]
    fn review_preserves_future_and_blocks_accidental_moves() {
        let mut app = App::default();
        app.stockfish.game.play_uci("e2e4").unwrap();
        app.stockfish.game.play_uci("e7e5").unwrap();
        let final_fen = app.stockfish.game.fen();
        send(&mut app, Message::Review(0));
        assert_eq!(app.stockfish.game.fen(), Game::default().fen());
        assert!(app.stockfish.review.is_some());
        send(&mut app, Message::Drag(Square::D2, Square::D4));
        assert_eq!(app.stockfish.game.fen(), Game::default().fen());
        send(&mut app, Message::Review(1));
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        send(&mut app, Message::Review(2));
        assert_eq!(app.stockfish.game.fen(), final_fen);
        assert!(app.stockfish.review.is_none());
    }

    #[test]
    fn undo_takes_back_human_and_engine_moves_and_cancels_search() {
        let mut app = App::default();
        app.stockfish.game.play_uci("e2e4").unwrap();
        app.stockfish.game.play_uci("e7e5").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        app.ui.search_cancel = Some(Arc::clone(&cancel));
        app.ui.busy = true;
        let old_generation = app.ui.generation;
        send(&mut app, Message::Undo);
        assert_eq!(app.stockfish.game.fen(), Game::default().fen());
        assert!(cancel.load(Ordering::Relaxed));
        assert!(!app.ui.busy);
        assert_ne!(app.ui.generation, old_generation);
        send(
            &mut app,
            Message::Engine(old_generation, Err("stale".into())),
        );
        assert_eq!(app.ui.notice, "Move undone");
    }

    #[test]
    fn local_game_endings_and_undo_do_not_start_the_engine() {
        let mut app = App::default();
        show(&mut app, Screen::Local);
        send(&mut app, Message::MoveTextChanged("e2e4".into()));
        send(&mut app, Message::SubmitMove);
        send(&mut app, Message::MoveTextChanged("e7e5".into()));
        send(&mut app, Message::SubmitMove);
        assert_eq!(app.local.game.moves(), ["e4", "e5"]);
        assert!(!app.ui.busy);
        send(&mut app, Message::RequestDraw);
        assert_eq!(app.ui.confirmation, Some(Confirmation::AgreeDraw));
        send(&mut app, Message::CancelResult);
        assert!(!app.local.game.is_game_over());
        send(&mut app, Message::RequestResign);
        assert_eq!(app.ui.confirmation, Some(Confirmation::Resign(Side::White)));
        send(&mut app, Message::ConfirmResult);
        assert_eq!(app.local.game.result(), "0-1");
        send(&mut app, Message::Undo);
        assert!(!app.local.game.is_game_over());
        assert_eq!(app.local.game.moves().len(), 2);
        assert!(!app.ui.busy);
        assert_eq!(app.local.last_archived_pgn, None);
    }

    #[test]
    fn fen_input_keeps_game_on_error_and_loads_valid_position() {
        let mut app = App::default();
        show(&mut app, Screen::Local);
        let original = app.local.game.fen();
        send(&mut app, Message::FenChanged("bad fen".into()));
        send(&mut app, Message::LoadFen);
        assert_eq!(app.local.game.fen(), original);
        let fen = "r3k2r/8/8/8/8/8/8/R3K2R w KQkq - 0 1";
        send(&mut app, Message::FenChanged(fen.into()));
        send(&mut app, Message::LoadFen);
        assert_eq!(app.local.game.fen(), fen);
        assert_eq!(app.ui.notice, "FEN loaded as a new game");
        // The Stockfish session is a different session and keeps its own board.
        assert_eq!(app.stockfish.game.fen(), Game::default().fen());
        assert!(!app.ui.busy);
    }

    #[test]
    fn local_clock_blocks_paused_moves_switches_and_pauses_for_review() {
        let mut app = App::default();
        show(&mut app, Screen::Local);
        send(&mut app, Message::ClockPreset(ClockPreset::ThreePlusTwo));
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        assert!(app.local.game.moves().is_empty());
        send(&mut app, Message::ClockToggle);
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        assert_eq!(app.local.game.moves(), ["e4"]);
        assert_eq!(app.local.clock.running_side(), Some(Side::Black));
        send(&mut app, Message::Review(0));
        assert_eq!(app.local.clock.running_side(), None);
        send(&mut app, Message::Review(1));
        assert_eq!(app.local.clock.running_side(), None);
        send(&mut app, Message::Undo);
        assert_eq!(
            app.local.clock.remaining(Side::White),
            Duration::from_secs(180)
        );
        assert_eq!(app.local.clock.running_side(), None);
    }

    #[test]
    fn clock_flags_before_accepting_a_late_move() {
        let mut app = App::default();
        show(&mut app, Screen::Local);
        app.local.clock = Clock::new(ClockPreset::ThreePlusTwo);
        app.local
            .clock
            .start(Side::White, Instant::now() - Duration::from_secs(181));
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        assert!(app.local.game.moves().is_empty());
        assert_eq!(app.local.game.result(), "0-1");
        assert!(app.local.game.is_game_over());
        assert!(app.ui.notice.contains("ran out of time"));
    }

    #[test]
    fn update_result_is_independent_of_game_state() {
        let mut app = App::default();
        app.update_checking = true;
        send(
            &mut app,
            Message::UpdateChecked(Ok(UpdateStatus::Available("1.0.0".into()))),
        );
        assert!(!app.update_checking);
        assert!(matches!(
            app.update_status,
            Some(Ok(UpdateStatus::Available(_)))
        ));
        assert_eq!(app.stockfish.game.fen(), Game::default().fen());
    }

    #[test]
    fn switching_screens_keeps_engine_tasks_scoped() {
        let mut app = App::default();
        app.stockfish.game.play_uci("e2e4").unwrap();
        app.ui.busy = true;
        let cancel = Arc::new(AtomicBool::new(false));
        app.ui.search_cancel = Some(Arc::clone(&cancel));
        let stockfish_generation = app.ui.generation;
        // Leaving Stockfish cancels its search and clears the transient task state.
        show(&mut app, Screen::Local);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(!app.ui.busy);
        assert_ne!(app.ui.generation, stockfish_generation);
        send(&mut app, Message::Drag(Square::D2, Square::D4));
        assert_eq!(app.local.game.moves(), ["d4"]);
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        // Analysis runs its own search; a late Stockfish result is stale and ignored.
        show(&mut app, Screen::Analysis);
        let local_generation = app.ui.generation;
        send(&mut app, Message::Drag(Square::G1, Square::F3));
        assert_eq!(app.analysis.game.moves(), ["Nf3"]);
        assert!(app.ui.busy);
        send(
            &mut app,
            Message::Engine(stockfish_generation, Ok(hint("e7e5"))),
        );
        assert!(app.ui.busy);
        assert!(app.ui.hint.is_none());
        assert_eq!(app.analysis.game.moves(), ["Nf3"]);
        // While on a Play screen, an Analysis-scoped report or engine result is not applied.
        show(&mut app, Screen::Local);
        let playback_generation = app.ui.generation;
        assert_ne!(playback_generation, local_generation);
        send(
            &mut app,
            Message::Engine(playback_generation, Ok(hint("e7e5"))),
        );
        send(
            &mut app,
            Message::Report(playback_generation, Ok(sample_report())),
        );
        assert!(app.ui.hint.is_none());
        assert!(app.analysis.report.is_none());
        assert_eq!(app.analysis.game.moves(), ["Nf3"]);
        // Returning to Stockfish restarts its pending engine reply at the new generation.
        show(&mut app, Screen::Stockfish);
        assert!(app.ui.busy);
        let restarted_generation = app.ui.generation;
        assert_ne!(restarted_generation, stockfish_generation);
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        assert_eq!(app.local.game.moves(), ["d4"]);
        send(
            &mut app,
            Message::Engine(
                restarted_generation,
                Ok(Analysis {
                    best_move: "e7e5".into(),
                    score: "0.20".into(),
                    depth: 4,
                }),
            ),
        );
        assert_eq!(app.stockfish.game.moves(), ["e4", "e5"]);
        assert!(!app.ui.busy);
        assert_eq!(app.local.game.moves(), ["d4"]);
        assert_eq!(app.analysis.game.moves(), ["Nf3"]);
    }

    #[test]
    fn completed_games_are_archived_once_and_open_for_analysis() {
        let mut app = App::default();
        show(&mut app, Screen::Local);
        let dir = temp_dir("history");
        app.archive_dir = Some(dir.clone());
        app.local.game.play_uci("e2e4").unwrap();
        send(&mut app, Message::RequestDraw);
        send(&mut app, Message::ConfirmResult);
        send(&mut app, Message::Flip);
        assert_eq!(archive::load(&dir).unwrap().0.len(), 1);
        show(&mut app, Screen::Library);
        assert_eq!(app.archive_entries.len(), 1);
        send(&mut app, Message::OpenArchived(0));
        assert_eq!(app.screen, Screen::Analysis);
        assert_eq!(app.analysis.game.result(), "1/2-1/2");
        assert_eq!(app.ui.notice, "Archived game loaded for analysis");
        // The archived game is an Analysis copy; the live Local game is still over.
        send(&mut app, Message::Undo);
        assert!(!app.analysis.game.is_game_over());
        assert!(app.local.game.is_game_over());
        show(&mut app, Screen::Local);
        assert!(app.local.game.is_game_over());
        assert!(app.local.flipped);
        assert_eq!(app.ui.notice, "Game over: 1/2-1/2");
        assert_eq!(archive::load(&dir).unwrap().0.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn all_screens_construct_at_narrow_and_maximized_sizes() {
        let mut app = App::default();
        let sizes = [
            Size::new(520.0, 500.0),
            Size::new(900.0, 700.0),
            Size::new(1200.0, 800.0),
            Size::new(1920.0, 1080.0),
        ];
        app.stockfish.game.play_uci("e2e4").unwrap();
        app.stockfish.game.play_uci("e7e5").unwrap();
        app.local.game.play_uci("d2d4").unwrap();
        app.analysis.game.play_uci("e2e4").unwrap();
        app.analysis.report = Some(sample_report());
        for size in sizes {
            for screen in Screen::ALL {
                app.screen = screen;
                match screen {
                    Screen::Stockfish | Screen::Local | Screen::Analysis => {
                        for tab in [PanelTab::Moves, PanelTab::Actions, PanelTab::Position] {
                            app.ui.panel_tab = tab;
                            let _ = app.view();
                            let _ = app.layout(size);
                        }
                    }
                    Screen::Library | Screen::Settings => {
                        let _ = app.layout(size);
                    }
                }
            }
            // Confirmation prompts on each board screen.
            app.screen = Screen::Stockfish;
            app.ui.panel_tab = PanelTab::Actions;
            app.ui.confirmation = Some(Confirmation::Resign(Side::White));
            let _ = app.layout(size);
            app.screen = Screen::Local;
            app.ui.confirmation = Some(Confirmation::AgreeDraw);
            let _ = app.layout(size);
            app.ui.confirmation = None;
            // Promotion overlay on Stockfish.
            app.screen = Screen::Stockfish;
            app.ui.panel_tab = PanelTab::Moves;
            app.ui.pending_promotion = Some((Square::A7, Square::A8));
            let _ = app.layout(size);
            app.ui.pending_promotion = None;
            // Incoming game prompt on Analysis, on both tabs.
            app.screen = Screen::Analysis;
            app.pending_replace = Some(PendingCopy {
                game: Game::default(),
                flipped: true,
            });
            app.ui.confirmation = Some(Confirmation::ReplaceAnalysis);
            for tab in [PanelTab::Moves, PanelTab::Actions] {
                app.ui.panel_tab = tab;
                let _ = app.layout(size);
            }
            app.pending_replace = None;
            app.ui.confirmation = None;
            // Resume prompt on Library; Settings with update and error states.
            app.screen = Screen::Library;
            app.pending_resume = Some(0);
            let _ = app.layout(size);
            app.pending_resume = None;
            app.screen = Screen::Settings;
            for checking in [false, true] {
                app.update_checking = checking;
                for status in [
                    None,
                    Some(Ok(UpdateStatus::Available("0.8.0".into()))),
                    Some(Ok(UpdateStatus::Current("0.8.0".into()))),
                    Some(Err("offline".into())),
                ] {
                    app.update_status = status;
                    let _ = app.layout(size);
                }
            }
            app.update_checking = false;
            app.settings_error = Some("Cannot save appearance settings".into());
            let _ = app.layout(size);
            app.settings_error = None;
        }
        app.update_status = None;
    }

    #[test]
    fn engine_reply_is_applied_and_error_is_shown() {
        let mut app = App::default();
        app.stockfish.game.play_uci("e2e4").unwrap();
        app.ui.busy = true;
        let generation = app.ui.generation;
        send(
            &mut app,
            Message::Engine(
                generation,
                Ok(Analysis {
                    best_move: "e7e5".into(),
                    score: "0.00".into(),
                    depth: 4,
                }),
            ),
        );
        assert_eq!(app.stockfish.game.moves(), ["e4", "e5"]);
        assert!(!app.ui.busy);
        send(
            &mut app,
            Message::Engine(generation, Err("engine unavailable".into())),
        );
        assert_eq!(app.ui.notice, "engine unavailable");
    }

    // ----- F4: screens, identity and single-window transitions -----

    #[test]
    fn board_clicks_and_panel_fields_read_the_same_state() {
        let mut app = App::default();
        show(&mut app, Screen::Local);
        send(&mut app, Message::Click(Square::E2));
        assert_eq!(app.ui.selected, Some(Square::E2));
        assert!(app
            .local
            .game
            .legal_targets(Square::E2)
            .contains(&Square::E4));
        send(&mut app, Message::Click(Square::E4));
        assert_eq!(app.ui.selected, None);
        assert_eq!(app.local.game.moves(), ["e4"]);
        assert_eq!(app.local.full_game().numbered_moves(), ["1. e4"]);
        assert_eq!(app.ui.notice, "Black to move");
        // The move belongs to the Local session; the other sessions are untouched.
        assert!(app.stockfish.game.moves().is_empty());
        assert!(app.analysis.game.moves().is_empty());
    }

    #[test]
    fn stockfish_local_and_analysis_sessions_stay_independent() {
        let mut app = App::default();
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        assert!(app.ui.busy);
        send(&mut app, Message::Flip);
        assert!(app.stockfish.flipped);
        // Switching to Local cancels the Stockfish search but keeps its game.
        show(&mut app, Screen::Local);
        assert!(!app.ui.busy);
        assert!(app.local.game.moves().is_empty());
        assert!(!app.local.flipped);
        assert!(!app.local.clock.enabled());
        send(&mut app, Message::Flip);
        send(&mut app, Message::ClockPreset(ClockPreset::ThreePlusTwo));
        send(&mut app, Message::ClockToggle);
        send(&mut app, Message::Drag(Square::D2, Square::D4));
        assert_eq!(app.local.game.moves(), ["d4"]);
        assert!(app.local.flipped);
        assert!(app.local.clock.enabled());
        assert_eq!(app.local.clock.running_side(), Some(Side::Black));
        // A global tick drives the Local clock on the Local screen only.
        let _ = app.subscription();
        let _ = app.update(Message::Tick);
        assert_eq!(app.local.clock.running_side(), Some(Side::Black));
        assert!(app.local.clock.remaining(Side::Black) <= Duration::from_secs(180));
        // Leaving Local pauses its clock and keeps its remaining time.
        send(&mut app, Message::ClockToggle);
        assert_eq!(app.local.clock.running_side(), None);
        send(&mut app, Message::ClockToggle);
        assert_eq!(app.local.clock.running_side(), Some(Side::Black));
        send(&mut app, Message::Tick);
        show(&mut app, Screen::Stockfish);
        assert_eq!(app.local.clock.running_side(), None);
        assert!(app.local.clock.enabled());
        assert_eq!(app.local.game.moves(), ["d4"]);
        assert!(app.local.flipped);
        // Returning to Stockfish restarts the engine reply and keeps its flip.
        assert!(app.ui.busy);
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        assert!(app.stockfish.flipped);
        assert_eq!(app.stockfish.clock.running_side(), None);
    }

    #[test]
    fn play_as_only_resets_an_unstarted_game() {
        let mut app = App::default();
        // Selecting the current side again is never a reset.
        send(&mut app, Message::Player(Player::White));
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        send(&mut app, Message::Player(Player::White));
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        // A started game refuses a side change instead of silently discarding it.
        send(&mut app, Message::Player(Player::Black));
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        assert_eq!(app.stockfish.player, Player::White);
        assert!(!app.stockfish.flipped);
        assert!(app.ui.notice.contains("new game"));
        // On the Local screen side selection does not exist and is ignored.
        show(&mut app, Screen::Local);
        let notice = app.ui.notice.clone();
        send(&mut app, Message::Player(Player::Black));
        assert_eq!(app.local.player, Player::White);
        assert!(!app.local.flipped);
        assert_eq!(app.ui.notice, notice);
    }

    #[test]
    fn play_as_change_before_the_first_move_starts_a_fresh_game() {
        let mut app = App::default();
        send(&mut app, Message::Player(Player::Black));
        assert_eq!(app.stockfish.player, Player::Black);
        assert!(app.stockfish.flipped);
        assert!(app.stockfish.game.moves().is_empty());
        assert_eq!(app.stockfish.game.fen(), Game::default().fen());
        assert!(app.ui.busy, "Stockfish moves first as White");
        let old_generation = app.ui.generation;
        send(&mut app, Message::Player(Player::White));
        assert_eq!(app.stockfish.player, Player::White);
        assert!(!app.stockfish.flipped);
        assert!(!app.ui.busy);
        assert_ne!(app.ui.generation, old_generation);
        assert!(app.stockfish.game.moves().is_empty());
        assert!(app.ui.notice.contains("you play White"));
    }

    #[test]
    fn copy_to_analysis_switches_screen_and_confirms_there() {
        let mut app = App::default();
        show(&mut app, Screen::Local);
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        send(&mut app, Message::Drag(Square::E7, Square::E5));
        send(&mut app, Message::Drag(Square::D2, Square::D4));
        send(&mut app, Message::Flip);
        // Analysis is a separate session; the first copy switches there immediately.
        send(&mut app, Message::CopyToAnalysis);
        assert_eq!(app.screen, Screen::Analysis);
        assert_eq!(app.analysis.game.moves(), ["e4", "e5", "d4"]);
        assert!(app.analysis.flipped);
        assert!(app.ui.confirmation.is_none());
        assert_eq!(
            app.ui.notice,
            "Game copied from Play — this screen is independent from your Play games"
        );
        assert_eq!(app.local.game.moves(), ["e4", "e5", "d4"]);
        // Analysis works on its own line; a second copy must be confirmed here.
        send(&mut app, Message::Drag(Square::E5, Square::D4));
        assert_eq!(app.analysis.game.moves(), ["e4", "e5", "d4", "exd4"]);
        assert!(app.ui.busy);
        show(&mut app, Screen::Local);
        send(&mut app, Message::Drag(Square::C7, Square::C5));
        assert_eq!(app.local.game.moves(), ["e4", "e5", "d4", "c5"]);
        send(&mut app, Message::CopyToAnalysis);
        assert_eq!(app.screen, Screen::Analysis);
        assert_eq!(app.ui.confirmation, Some(Confirmation::ReplaceAnalysis));
        assert_eq!(
            app.pending_replace.as_ref().unwrap().game.moves(),
            ["e4", "e5", "d4", "c5"]
        );
        // The question lives only in the prompt banner; the status line stays neutral.
        assert_eq!(
            app.ui.notice,
            "Incoming game from Play — waiting for your decision"
        );
        assert!(!app.ui.notice.contains("Replace the Analysis board"));
        assert_eq!(app.analysis.game.moves(), ["e4", "e5", "d4", "exd4"]);
        // The prompt blocks the Analysis board until it is answered.
        send(&mut app, Message::Drag(Square::D2, Square::D3));
        assert_eq!(app.ui.confirmation, Some(Confirmation::ReplaceAnalysis));
        assert!(app.ui.notice.contains("incoming game"));
        // Cancelling keeps the Analysis line as it was.
        send(&mut app, Message::CancelResult);
        assert!(app.ui.confirmation.is_none());
        assert!(app.pending_replace.is_none());
        assert_eq!(app.analysis.game.moves(), ["e4", "e5", "d4", "exd4"]);
        // Leaving the screen dismisses the prompt without changing either session.
        show(&mut app, Screen::Local);
        send(&mut app, Message::CopyToAnalysis);
        assert_eq!(app.ui.confirmation, Some(Confirmation::ReplaceAnalysis));
        show(&mut app, Screen::Local);
        assert!(app.ui.confirmation.is_none());
        assert!(app.pending_replace.is_none());
        assert_eq!(app.analysis.game.moves(), ["e4", "e5", "d4", "exd4"]);
        // Confirming replaces only the Analysis board with the Play line.
        send(&mut app, Message::CopyToAnalysis);
        send(&mut app, Message::ConfirmResult);
        assert_eq!(app.screen, Screen::Analysis);
        assert!(app.ui.confirmation.is_none());
        assert!(app.pending_replace.is_none());
        assert!(app.ui.hint.is_none());
        assert!(!app.ui.busy);
        assert_eq!(app.analysis.game.moves(), ["e4", "e5", "d4", "c5"]);
        assert!(app.analysis.review.is_none());
        assert!(app.analysis.report.is_none());
        assert_eq!(app.local.game.moves(), ["e4", "e5", "d4", "c5"]);
    }

    #[test]
    fn switching_screens_preserves_each_session_and_clears_transient_state() {
        let mut app = App::default();
        app.stockfish.game.play_uci("e2e4").unwrap();
        app.ui.selected = Some(Square::D2);
        app.ui.pending_promotion = Some((Square::A7, Square::A8));
        app.ui.confirmation = Some(Confirmation::Resign(Side::White));
        app.ui.hint = Some(hint("d2d4"));
        app.ui.panel_tab = PanelTab::Position;
        app.ui.notice = "Thinking…".into();
        app.pending_resume = Some(0);
        let generation = app.ui.generation;
        show(&mut app, Screen::Local);
        assert_eq!(app.ui.selected, None);
        assert_eq!(app.ui.pending_promotion, None);
        assert_eq!(app.ui.confirmation, None);
        assert!(app.ui.hint.is_none());
        assert_eq!(app.pending_resume, None);
        assert_eq!(app.ui.panel_tab, PanelTab::Moves);
        assert_ne!(app.ui.generation, generation);
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        assert!(app.local.game.moves().is_empty());
        // Analysis with a pending incoming game: leaving drops the prompt, not the line.
        show(&mut app, Screen::Analysis);
        app.analysis.game.play_uci("d2d4").unwrap();
        app.pending_replace = Some(PendingCopy {
            game: Game::default(),
            flipped: true,
        });
        app.ui.confirmation = Some(Confirmation::ReplaceAnalysis);
        show(&mut app, Screen::Library);
        assert!(app.pending_replace.is_none());
        assert_eq!(app.ui.confirmation, None);
        assert_eq!(app.analysis.game.moves(), ["d4"]);
        // Library is History only and loads its lists when entered.
        assert_eq!(app.title(), "Ferrum Chess — Library");
        assert_eq!(app.pill_text(), "History");
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        // Back to Stockfish: session intact, engine reply restarted.
        show(&mut app, Screen::Stockfish);
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        assert!(app.ui.busy);
        assert_eq!(app.ui.notice, "Stockfish is thinking…");
        assert!(app.local.game.moves().is_empty());
    }

    #[test]
    fn navigating_to_the_active_screen_is_a_noop() {
        let mut app = App::default();
        app.stockfish.game.play_uci("e2e4").unwrap();
        app.ui.selected = Some(Square::D2);
        app.ui.busy = true;
        let cancel = Arc::new(AtomicBool::new(false));
        app.ui.search_cancel = Some(Arc::clone(&cancel));
        let generation = app.ui.generation;
        send(&mut app, Message::Panel(PanelTab::Position));
        let notice = app.ui.notice.clone();
        // Clicking the active destination keeps task, selection, panel tab and notice.
        send(&mut app, Message::Navigate(Screen::Stockfish));
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(app.ui.busy);
        assert_eq!(app.ui.selected, Some(Square::D2));
        assert_eq!(app.ui.panel_tab, PanelTab::Position);
        assert_eq!(app.ui.notice, notice);
        assert_eq!(app.ui.generation, generation);
    }

    #[test]
    fn switching_away_cancels_analysis_tasks_and_keeps_report() {
        let mut app = App::default();
        show(&mut app, Screen::Analysis);
        app.analysis.game.play_uci("e2e4").unwrap();
        app.analysis.report = Some(sample_report());
        let cancel = Arc::new(AtomicBool::new(false));
        app.ui.search_cancel = Some(Arc::clone(&cancel));
        app.ui.busy = true;
        app.ui.report_progress = Some(Arc::new(AtomicUsize::new(2)));
        app.ui.hint = Some(hint("d2d4"));
        let generation = app.ui.generation;
        show(&mut app, Screen::Library);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(!app.ui.busy);
        assert!(app.ui.report_progress.is_none());
        assert!(app.ui.hint.is_none());
        assert_ne!(app.ui.generation, generation);
        // A completed review belongs to the Analysis session and survives the switch.
        assert!(app.analysis.report.is_some());
        assert_eq!(app.analysis.game.moves(), ["e4"]);
        // Late results from the cancelled task are ignored.
        send(&mut app, Message::Report(generation, Ok(sample_report())));
        send(&mut app, Message::Engine(generation, Ok(hint("d2d4"))));
        assert!(!app.ui.busy);
        assert!(app.ui.hint.is_none());
        show(&mut app, Screen::Analysis);
        assert!(app.analysis.report.is_some());
        assert!(!app.ui.busy);
        assert!(app.ui.notice.starts_with("Analysis board"));
        assert_eq!(app.pill_text(), "Review ready");
    }

    #[test]
    fn resuming_a_session_targets_the_matching_play_screen() {
        let mut app = App::default();
        let dir = temp_dir("resume");
        app.session_dir = Some(dir.clone());
        show(&mut app, Screen::Local);
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        let saved_local = app.local.game.fen();
        send(&mut app, Message::SaveSession);
        send(&mut app, Message::Drag(Square::E7, Square::E5));
        assert_eq!(app.local.game.moves(), ["e4", "e5"]);
        app.stockfish.game.play_uci("d2d4").unwrap();
        app.analysis.game.play_uci("g1f3").unwrap();
        show(&mut app, Screen::Library);
        assert_eq!(app.session_entries.len(), 1);
        // Only the Library screen (History) accepts resume requests.
        show(&mut app, Screen::Settings);
        send(&mut app, Message::RequestResume(0));
        assert_eq!(app.pending_resume, None);
        send(&mut app, Message::ConfirmResume);
        assert_eq!(app.screen, Screen::Settings);
        assert_eq!(app.local.game.moves(), ["e4", "e5"]);
        show(&mut app, Screen::Library);
        assert_eq!(app.session_entries.len(), 1);
        send(&mut app, Message::RequestResume(0));
        assert_eq!(app.pending_resume, Some(0));
        send(&mut app, Message::ConfirmResume);
        assert_eq!(app.screen, Screen::Local);
        assert_eq!(app.pending_resume, None);
        assert_eq!(app.local.game.fen(), saved_local);
        assert!(!app.local.clock.enabled());
        assert_eq!(app.stockfish.game.moves(), ["d4"]);
        assert_eq!(app.analysis.game.moves(), ["Nf3"]);
        assert_eq!(app.ui.notice, "Session restored; clock is off");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resuming_a_stockfish_session_restores_state_and_engine_turn() {
        let mut app = App::default();
        let dir = temp_dir("resume-sf");
        // Older session: human (White) to move after 1. e4 e5.
        let mut human_turn = Game::default();
        human_turn.play_uci("e2e4").unwrap();
        human_turn.play_uci("e7e5").unwrap();
        session::save(
            &dir,
            &Session {
                game: human_turn,
                mode: SessionMode::Stockfish,
                player: Side::White,
                flipped: false,
                depth: 8,
            },
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        // Newer session: engine (Black) to move after 1. e4.
        let mut engine_turn = Game::default();
        engine_turn.play_uci("e2e4").unwrap();
        session::save(
            &dir,
            &Session {
                game: engine_turn,
                mode: SessionMode::Stockfish,
                player: Side::White,
                flipped: true,
                depth: 8,
            },
        )
        .unwrap();
        app.session_dir = Some(dir.clone());
        show(&mut app, Screen::Library);
        assert_eq!(app.session_entries.len(), 2);
        // Newest first: resuming index 0 restores an engine-to-move game and restarts the search.
        send(&mut app, Message::RequestResume(0));
        send(&mut app, Message::ConfirmResume);
        assert_eq!(app.screen, Screen::Stockfish);
        assert_eq!(app.stockfish.depth, 8);
        assert_eq!(app.stockfish.player, Player::White);
        assert!(app.stockfish.flipped);
        assert_eq!(app.stockfish.game.moves(), ["e4"]);
        assert!(app.ui.busy);
        assert_eq!(app.ui.notice, "Stockfish is thinking…");
        assert!(!app.stockfish.clock.enabled());
        // Index 1 has the human to move: no search starts and the clock stays off.
        show(&mut app, Screen::Library);
        send(&mut app, Message::RequestResume(1));
        send(&mut app, Message::ConfirmResume);
        assert_eq!(app.screen, Screen::Stockfish);
        assert_eq!(app.stockfish.game.moves(), ["e4", "e5"]);
        assert_eq!(app.stockfish.depth, 8);
        assert!(!app.stockfish.flipped);
        assert!(!app.ui.busy);
        assert_eq!(app.ui.notice, "Session restored; clock is off");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn depth_is_per_screen_and_invalidates_only_its_review() {
        let mut app = App::default();
        show(&mut app, Screen::Analysis);
        app.analysis.game.play_uci("e2e4").unwrap();
        app.analysis.report = Some(sample_report());
        send(&mut app, Message::Depth(14));
        assert_eq!(app.analysis.depth, 14);
        assert_eq!(app.ui.panel_tab, PanelTab::Moves);
        assert!(app.analysis.report.is_none());
        assert!(app.ui.busy);
        assert_eq!(app.stockfish.depth, 10);
        show(&mut app, Screen::Stockfish);
        send(&mut app, Message::Depth(6));
        assert_eq!(app.stockfish.depth, 6);
        assert!(!app.ui.busy);
        assert_eq!(app.local.depth, 10);
        assert_eq!(app.analysis.depth, 14);
        send(&mut app, Message::Depth(0));
        assert_eq!(app.stockfish.depth, 6);
        // Changing depth on the Local screen is ignored.
        show(&mut app, Screen::Local);
        send(&mut app, Message::Depth(12));
        assert_eq!(app.local.depth, 10);
    }

    #[test]
    fn stale_review_results_and_mismatched_report_rows_are_rejected() {
        let mut app = App::default();
        show(&mut app, Screen::Analysis);
        app.analysis.game.play_uci("e2e4").unwrap();
        app.analysis.game.play_uci("e7e5").unwrap();
        let generation = app.ui.generation;
        send(&mut app, Message::Report(generation, Ok(sample_report())));
        assert!(app.analysis.report.is_some());
        // A line change cancels and invalidates the review that was running.
        let stale = app.ui.generation;
        send(&mut app, Message::Drag(Square::D2, Square::D4));
        assert!(app.analysis.report.is_none());
        send(&mut app, Message::Report(stale, Ok(sample_report())));
        assert!(app.analysis.report.is_none());
        // A report row that does not fit the board is dropped instead of moving the board.
        let mut long = sample_report();
        for _ in 0..4 {
            long.moves.push(sample_review("1. e4", "d2d4"));
        }
        app.analysis.report = Some(long);
        let before = app.analysis.game.fen();
        send(&mut app, Message::ReportMove(4));
        assert!(app.analysis.report.is_none());
        assert!(app.analysis.review.is_none());
        assert_eq!(app.analysis.game.fen(), before);
        assert!(app.ui.hint.is_none());
        assert!(app.ui.notice.contains("no longer matches"));
    }

    #[test]
    fn position_hint_is_cleared_when_the_board_changes() {
        let mut app = App::default();
        show(&mut app, Screen::Analysis);
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        let generation = app.ui.generation;
        send(&mut app, Message::Engine(generation, Ok(hint("e7e5"))));
        assert_eq!(app.ui.hint.as_ref().unwrap().best_move, "e7e5");
        // Analysis never auto-plays the engine's suggestion.
        assert_eq!(app.analysis.game.moves(), ["e4"]);
        assert!(!app.ui.busy);
        send(&mut app, Message::Drag(Square::E7, Square::E5));
        assert_eq!(app.analysis.game.moves(), ["e4", "e5"]);
        assert!(app.ui.hint.is_none());
    }

    #[test]
    fn opening_a_pgn_replaces_state_only_when_a_current_game_is_returned() {
        let mut app = App::default();
        show(&mut app, Screen::Local);
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        app.local.flipped = true;
        app.ui.selected = Some(Square::D2);
        let generation = app.ui.generation;
        // Cancelling the dialog leaves the game, selection and flags untouched.
        send(&mut app, Message::Opened(generation, Ok(None)));
        assert_eq!(app.local.game.moves(), ["e4"]);
        assert_eq!(app.ui.selected, Some(Square::D2));
        assert!(app.local.flipped);
        assert!(!app.ui.busy);
        // A result from an older generation (state changed while the dialog was open) is ignored.
        let loaded = Game::from_pgn(b"1. d4 d5 2. c4 *").unwrap();
        send(
            &mut app,
            Message::Opened(
                generation.wrapping_sub(1),
                Ok(Some(Box::new(loaded.clone()))),
            ),
        );
        assert_eq!(app.local.game.moves(), ["e4"]);
        assert!(app.ui.notice.contains("PGN not loaded"));
        // A current result replaces the active screen's game only.
        send(
            &mut app,
            Message::Opened(generation, Ok(Some(Box::new(loaded)))),
        );
        assert_eq!(app.local.game.moves(), ["d4", "d5", "c4"]);
        assert_eq!(app.ui.selected, None);
        assert_eq!(app.ui.notice, "PGN loaded");
        assert!(app.stockfish.game.moves().is_empty());
        assert!(app.analysis.game.moves().is_empty());
        let generation = app.ui.generation;
        send(&mut app, Message::Opened(generation, Err("broken".into())));
        assert!(app.ui.notice.contains("broken"));
        assert_eq!(app.local.game.moves(), ["d4", "d5", "c4"]);
        // Save results carry the generation too: stale ones are ignored, current ones shown.
        send(
            &mut app,
            Message::Saved(generation.wrapping_sub(1), Ok(true)),
        );
        assert!(app.ui.notice.contains("broken"));
        send(&mut app, Message::Saved(generation, Ok(true)));
        assert_eq!(app.ui.notice, "PGN saved");
    }

    #[test]
    fn review_cursor_matches_the_board_and_move_list() {
        let mut app = App::default();
        show(&mut app, Screen::Local);
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        send(&mut app, Message::Drag(Square::E7, Square::E5));
        send(&mut app, Message::Drag(Square::G1, Square::F3));
        assert_eq!(app.local.game.moves().len(), 3);
        send(&mut app, Message::Review(1));
        assert_eq!(app.local.game.moves().len(), 1);
        assert_eq!(app.local.full_game().moves().len(), 3);
        assert_eq!(app.local.game.moves(), ["e4"]);
        assert_eq!(
            app.local.full_game().numbered_moves(),
            ["1. e4", "1... e5", "2. Nf3"]
        );
        assert!(app.ui.notice.contains("Reviewing move 1 of 3"));
        // Board edits are ignored until the cursor returns to the latest move.
        send(&mut app, Message::Drag(Square::D2, Square::D4));
        assert_eq!(app.local.game.moves(), ["e4"]);
        // The ">" button moves one ply forward in the full line.
        let next = (app.local.game.moves().len() + 1).min(app.local.full_game().moves().len());
        send(&mut app, Message::Review(next));
        assert_eq!(app.local.game.moves().len(), 2);
        assert_eq!(app.local.game.moves(), ["e4", "e5"]);
        assert!(app.local.review.is_some());
        let total = app.local.full_game().moves().len();
        send(&mut app, Message::Review(total));
        assert_eq!(app.local.game.moves().len(), 3);
        assert!(app.local.review.is_none());
        assert_eq!(app.local.game.moves(), ["e4", "e5", "Nf3"]);
    }

    #[test]
    fn draw_claim_is_refused_while_reviewing() {
        let mut app = App::default();
        show(&mut app, Screen::Local);
        for mv in [
            "g1f3", "g8f6", "f3g1", "f6g8", "g1f3", "g8f6", "f3g1", "f6g8",
        ] {
            send(&mut app, Message::MoveTextChanged(mv.into()));
            send(&mut app, Message::SubmitMove);
        }
        assert_eq!(app.local.game.moves().len(), 8);
        assert!(app.local.game.can_claim_repetition());
        send(&mut app, Message::Review(0));
        send(&mut app, Message::ClaimRepetition);
        assert!(!app.local.game.is_game_over());
        assert!(app.local.game.moves().is_empty());
        assert!(app.ui.notice.contains("Cannot claim a draw"));
        send(&mut app, Message::Review(8));
        assert!(app.local.review.is_none());
        send(&mut app, Message::ClaimRepetition);
        assert!(app.local.game.is_game_over());
        assert_eq!(app.local.game.result(), "1/2-1/2");
        assert_eq!(app.ui.notice, "Draw claimed by threefold repetition");
    }

    #[test]
    fn pending_resign_is_scoped_to_the_local_and_stockfish_screens() {
        let mut app = App::default();
        show(&mut app, Screen::Local);
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        send(&mut app, Message::RequestResign);
        assert_eq!(app.ui.confirmation, Some(Confirmation::Resign(Side::Black)));
        // Switching screens dismisses the prompt and leaves both games unfinished.
        show(&mut app, Screen::Stockfish);
        assert_eq!(app.ui.confirmation, None);
        assert!(!app.local.game.is_game_over());
        assert!(!app.stockfish.game.is_game_over());
        send(&mut app, Message::RequestResign);
        assert_eq!(app.ui.confirmation, Some(Confirmation::Resign(Side::White)));
        send(&mut app, Message::ConfirmResult);
        assert!(app.stockfish.game.is_game_over());
        assert_eq!(app.stockfish.game.result(), "0-1");
        assert!(!app.local.game.is_game_over());
        show(&mut app, Screen::Local);
        assert_eq!(app.ui.confirmation, None);
        assert_eq!(app.ui.notice, "Black to move");
        send(&mut app, Message::RequestResign);
        assert_eq!(app.ui.confirmation, Some(Confirmation::Resign(Side::Black)));
        send(&mut app, Message::ConfirmResult);
        assert!(app.local.game.is_game_over());
        assert_eq!(app.local.game.result(), "1-0");
    }

    #[test]
    fn opening_an_archived_game_opens_in_analysis_without_clobbering_play() {
        let mut app = App::default();
        let dir = temp_dir("archived");
        app.archive_dir = Some(dir.clone());
        show(&mut app, Screen::Local);
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        send(&mut app, Message::RequestResign);
        send(&mut app, Message::ConfirmResult);
        assert_eq!(archive::load(&dir).unwrap().0.len(), 1);
        // A live Stockfish game is in progress before History is opened.
        show(&mut app, Screen::Stockfish);
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        let live_fen = app.stockfish.game.fen();
        assert!(app.ui.busy);
        show(&mut app, Screen::Library);
        assert_eq!(app.archive_entries.len(), 1);
        send(&mut app, Message::OpenArchived(0));
        assert_eq!(app.screen, Screen::Analysis);
        assert_eq!(app.analysis.game.result(), "1-0");
        assert_eq!(app.ui.notice, "Archived game loaded for analysis");
        assert_eq!(app.stockfish.game.fen(), live_fen);
        assert_eq!(app.local.game.result(), "1-0");
        assert!(app.local.game.is_game_over());
        assert!(!app.ui.busy);
        show(&mut app, Screen::Stockfish);
        assert_eq!(app.stockfish.game.fen(), live_fen);
        assert!(app.ui.busy, "returning to Stockfish resumes its reply");
        assert_eq!(archive::load(&dir).unwrap().0.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn library_is_history_only_and_settings_is_a_separate_screen() {
        let mut app = App::default();
        app.stockfish.game.play_uci("e2e4").unwrap();
        let before = app.stockfish.game.fen();
        show(&mut app, Screen::Library);
        assert_eq!(app.title(), "Ferrum Chess — Library");
        assert_eq!(app.pill_text(), "History");
        for size in [
            Size::new(520.0, 500.0),
            Size::new(1200.0, 800.0),
            Size::new(1920.0, 1080.0),
        ] {
            let _ = app.layout(size);
        }
        assert_eq!(app.stockfish.game.fen(), before);
        // Board messages and resume requests are ignored outside their screens.
        send(&mut app, Message::RequestResume(0));
        send(&mut app, Message::Drag(Square::D2, Square::D4));
        send(&mut app, Message::CopyToAnalysis);
        assert_eq!(app.pending_resume, None);
        assert_eq!(app.screen, Screen::Library);
        assert_eq!(app.stockfish.game.fen(), before);
        assert!(app.analysis.game.moves().is_empty());
        // Settings is its own top-level destination, not a Library tab.
        show(&mut app, Screen::Settings);
        assert_eq!(app.title(), "Ferrum Chess — Settings");
        assert_eq!(
            app.screen_purpose(),
            "Appearance, coordinates and update checks — applied on every screen"
        );
        for size in [
            Size::new(520.0, 500.0),
            Size::new(1200.0, 800.0),
            Size::new(1920.0, 1080.0),
        ] {
            let _ = app.layout(size);
        }
        send(&mut app, Message::RequestResume(0));
        send(&mut app, Message::OpenArchived(0));
        send(&mut app, Message::ConfirmResume);
        send(&mut app, Message::Drag(Square::D2, Square::D4));
        send(&mut app, Message::CopyToAnalysis);
        assert_eq!(app.screen, Screen::Settings);
        assert_eq!(app.pending_resume, None);
        assert_eq!(app.stockfish.game.fen(), before);
        assert!(app.analysis.game.moves().is_empty());
    }

    #[test]
    fn settings_screen_edits_preferences_globally_and_persists() {
        let mut app = App::default();
        let dir = temp_dir("prefs");
        let file = dir.join("FerrumChess").join("preferences.ini");
        app.preferences_file = Some(file.clone());
        show(&mut app, Screen::Settings);
        assert_eq!(app.title(), "Ferrum Chess — Settings");
        assert_eq!(app.pill_text(), "Settings");
        send(&mut app, Message::BoardTheme(BoardTheme::Walnut));
        send(&mut app, Message::PieceSet(PieceSet::Meridian));
        send(&mut app, Message::Coordinates(false));
        assert!(app.settings_error.is_none());
        assert_eq!(
            app.preferences,
            Preferences {
                board: BoardTheme::Walnut,
                pieces: PieceSet::Meridian,
                coordinates: false,
            }
        );
        // The change is persisted and reads back from disk.
        assert_eq!(Preferences::load_from(&file), app.preferences);
        // It applies immediately on every board screen.
        for screen in [Screen::Stockfish, Screen::Local, Screen::Analysis] {
            show(&mut app, screen);
            let b = board(&app);
            assert_eq!(b.board_theme, BoardTheme::Walnut);
            assert_eq!(b.pieces, PieceSet::Meridian);
            assert!(!b.coordinates);
            let _ = app.layout(Size::new(1200.0, 800.0));
            let _ = app.layout(Size::new(520.0, 500.0));
        }
        // Appearance changes never touch the sessions.
        assert!(app.stockfish.game.moves().is_empty());
        assert!(app.local.game.moves().is_empty());
        assert!(app.analysis.game.moves().is_empty());
        show(&mut app, Screen::Settings);
        assert_eq!(app.preferences.board, BoardTheme::Walnut);
        assert_eq!(app.title(), "Ferrum Chess — Settings");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_title_reflects_update_check_state() {
        let mut app = App::default();
        show(&mut app, Screen::Settings);
        assert_eq!(app.title(), "Ferrum Chess — Settings");
        assert_eq!(app.pill_text(), "Settings");
        app.update_checking = true;
        assert_eq!(
            app.title(),
            "Ferrum Chess — Settings · Checking for updates…"
        );
        assert_eq!(app.pill_text(), "Checking for updates…");
        app.update_checking = false;
        send(
            &mut app,
            Message::UpdateChecked(Ok(UpdateStatus::Available("0.8.0".into()))),
        );
        assert_eq!(
            app.title(),
            "Ferrum Chess — Settings · Update 0.8.0 available"
        );
        assert_eq!(app.pill_text(), "Update 0.8.0 available");
        let _ = app.layout(Size::new(1200.0, 800.0));
        send(
            &mut app,
            Message::UpdateChecked(Ok(UpdateStatus::Current("0.8.0".into()))),
        );
        assert_eq!(app.title(), "Ferrum Chess — Settings · Up to date");
        send(&mut app, Message::UpdateChecked(Err("offline".into())));
        assert_eq!(app.title(), "Ferrum Chess — Settings · Update check failed");
        assert_eq!(app.pill_text(), "Update check failed");
        let _ = app.layout(Size::new(1200.0, 800.0));
        // The update state does not leak into the title or pill of other screens.
        show(&mut app, Screen::Library);
        assert_eq!(app.title(), "Ferrum Chess — Library");
        assert_eq!(app.pill_text(), "History");
        show(&mut app, Screen::Stockfish);
        assert_eq!(app.title(), "Ferrum Chess — Play vs Stockfish");
        assert_eq!(app.pill_text(), "Ready");
    }

    #[test]
    fn five_screen_navigation_preserves_sessions_and_pauses_clock() {
        let mut app = App::default();
        app.stockfish.game.play_uci("e2e4").unwrap();
        show(&mut app, Screen::Local);
        app.local.game.play_uci("d2d4").unwrap();
        send(&mut app, Message::ClockPreset(ClockPreset::ThreePlusTwo));
        send(&mut app, Message::ClockToggle);
        assert_eq!(app.local.clock.running_side(), Some(Side::Black));
        show(&mut app, Screen::Analysis);
        app.analysis.game.play_uci("g1f3").unwrap();
        // Walk through every destination; the sessions stay exactly as they were.
        for screen in [
            Screen::Library,
            Screen::Settings,
            Screen::Stockfish,
            Screen::Library,
            Screen::Analysis,
            Screen::Settings,
            Screen::Stockfish,
            Screen::Local,
        ] {
            show(&mut app, screen);
            assert!(app
                .title()
                .starts_with(&format!("Ferrum Chess — {}", screen.title())));
            if screen != Screen::Stockfish {
                assert!(!app.ui.busy, "leaving Stockfish cancels its search");
            }
            if screen != Screen::Local {
                assert_eq!(app.local.clock.running_side(), None);
            }
            assert_eq!(app.stockfish.game.moves(), ["e4"]);
            assert_eq!(app.local.game.moves(), ["d4"]);
            assert_eq!(app.analysis.game.moves(), ["Nf3"]);
        }
        // Entering Local again keeps the clock paused until the user starts it.
        assert_eq!(app.screen, Screen::Local);
        assert!(app.local.clock.enabled());
        assert_eq!(app.local.clock.running_side(), None);
    }

    #[test]
    fn preferences_apply_to_every_screen() {
        let mut app = App::default();
        app.preferences.board = BoardTheme::Slate;
        app.preferences.pieces = PieceSet::Meridian;
        app.preferences.coordinates = true;
        for screen in [Screen::Stockfish, Screen::Local, Screen::Analysis] {
            show(&mut app, screen);
            let b = board(&app);
            assert_eq!(b.board_theme, BoardTheme::Slate);
            assert_eq!(b.pieces, PieceSet::Meridian);
            assert!(b.coordinates);
            for size in [Size::new(520.0, 500.0), Size::new(1200.0, 800.0)] {
                let _ = app.layout(size);
            }
        }
        show(&mut app, Screen::Library);
        let _ = app.layout(Size::new(1000.0, 760.0));
        show(&mut app, Screen::Settings);
        assert_eq!(app.title(), "Ferrum Chess — Settings");
        for size in [Size::new(520.0, 500.0), Size::new(1200.0, 800.0)] {
            let _ = app.layout(size);
        }
        show(&mut app, Screen::Stockfish);
        assert_eq!(board(&app).board_theme, BoardTheme::Slate);
    }

    #[test]
    fn titles_identify_each_screen() {
        let mut app = App::default();
        assert_eq!(app.screen, Screen::Stockfish);
        assert_eq!(app.title(), "Ferrum Chess — Play vs Stockfish");
        show(&mut app, Screen::Local);
        assert_eq!(app.title(), "Ferrum Chess — Local game");
        show(&mut app, Screen::Analysis);
        assert_eq!(app.title(), "Ferrum Chess — Analysis");
        show(&mut app, Screen::Library);
        assert_eq!(app.title(), "Ferrum Chess — Library");
        show(&mut app, Screen::Settings);
        assert_eq!(app.title(), "Ferrum Chess — Settings");
        assert_eq!(Screen::ALL.len(), 5);
        for screen in Screen::ALL {
            assert!(!screen.symbol().is_empty());
            assert!(!screen.title().is_empty());
        }
    }

    #[test]
    fn titles_show_live_state_of_each_screen() {
        let mut app = App::default();
        // Stockfish: thinking, then idle after the engine replied.
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        assert_eq!(app.title(), "Ferrum Chess — Play vs Stockfish · Thinking…");
        let generation = app.ui.generation;
        send(&mut app, Message::Engine(generation, Ok(hint("e7e5"))));
        assert_eq!(app.title(), "Ferrum Chess — Play vs Stockfish");
        // Local: review cursor, clock and game over.
        show(&mut app, Screen::Local);
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        send(&mut app, Message::Drag(Square::E7, Square::E5));
        send(&mut app, Message::Drag(Square::G1, Square::F3));
        send(&mut app, Message::Review(1));
        assert_eq!(app.title(), "Ferrum Chess — Local game · Reviewing 1/3");
        send(&mut app, Message::Review(3));
        assert_eq!(app.title(), "Ferrum Chess — Local game");
        send(&mut app, Message::ClockPreset(ClockPreset::ThreePlusTwo));
        send(&mut app, Message::ClockToggle);
        assert_eq!(app.title(), "Ferrum Chess — Local game · Clock running");
        send(&mut app, Message::ClockToggle);
        assert_eq!(app.title(), "Ferrum Chess — Local game");
        send(&mut app, Message::RequestResign);
        send(&mut app, Message::ConfirmResult);
        assert_eq!(app.title(), "Ferrum Chess — Local game · Game over · 1-0");
        // Analysis: analyzing, incoming game prompt, review progress and cursor.
        show(&mut app, Screen::Analysis);
        send(&mut app, Message::Drag(Square::E2, Square::E4));
        assert_eq!(app.title(), "Ferrum Chess — Analysis · Analyzing…");
        let generation = app.ui.generation;
        send(&mut app, Message::Engine(generation, Ok(hint("e7e5"))));
        assert_eq!(app.title(), "Ferrum Chess — Analysis");
        show(&mut app, Screen::Stockfish);
        send(&mut app, Message::CopyToAnalysis);
        assert_eq!(app.screen, Screen::Analysis);
        assert_eq!(app.title(), "Ferrum Chess — Analysis · Incoming game");
        send(&mut app, Message::CancelResult);
        assert_eq!(app.title(), "Ferrum Chess — Analysis");
        app.ui.report_progress = Some(Arc::new(AtomicUsize::new(2)));
        assert_eq!(app.title(), "Ferrum Chess — Analysis · Reviewing game… 2/2");
        app.ui.report_progress = None;
        send(&mut app, Message::Review(0));
        assert_eq!(app.title(), "Ferrum Chess — Analysis · Reviewing 0/1");
        // Library: idle until a resume prompt is pending.
        show(&mut app, Screen::Library);
        assert_eq!(app.title(), "Ferrum Chess — Library");
        app.pending_resume = Some(0);
        assert_eq!(app.title(), "Ferrum Chess — Library · Confirm resume");
        app.pending_resume = None;
        assert_eq!(app.title(), "Ferrum Chess — Library");
    }

    #[test]
    fn default_state_starts_on_play_vs_stockfish_and_renders() {
        let app = App::default();
        assert_eq!(app.screen, Screen::Stockfish);
        assert_eq!(app.title(), "Ferrum Chess — Play vs Stockfish");
        assert!(app.local.game.moves().is_empty());
        assert!(app.analysis.game.moves().is_empty());
        assert!(app.analysis.report.is_none());
        assert_eq!(app.pill_text(), "Ready");
        let _ = app.subscription();
        let _ = app.layout(Size::new(1200.0, 800.0));
        let _ = app.layout(Size::new(520.0, 500.0));
        // Every screen exposes its own accent and symbol for the navigation bar.
        let accents: std::collections::HashSet<(u8, u8, u8)> = Screen::ALL
            .iter()
            .map(|s| {
                let c = s.accent();
                (
                    (c.r * 255.0) as u8,
                    (c.g * 255.0) as u8,
                    (c.b * 255.0) as u8,
                )
            })
            .collect();
        assert_eq!(accents.len(), 5);
    }
}
