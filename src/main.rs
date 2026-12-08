use std::collections::VecDeque;
use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use dbird::audio::{Audio, Sound};
use dbird::cli::{self, CliCommand, CliOptions, TelemetrySetting};
use dbird::game::{DeathCause, Game, Phase};
use dbird::online::OnlineSession;
use dbird::signals::ShutdownSignals;
use dbird::storage::HighScoreStore;
use dbird::telemetry::{self, FlapInput, RunEnding, RunRecorder};
use dbird::terminal::{TerminalSession, install_panic_hook};
use dbird::theme::ThemeState;
use dbird::ui::{self, UiOptions};
use dbird::update;
use ratatui::layout::Rect;

// Preserve the original 60 Hz mechanics while sampling motion at 120 Hz.
const PHYSICS_STEP: Duration = Duration::from_nanos(16_666_667);
const RENDER_FRAME_TIME: Duration = Duration::from_nanos(8_333_333);
const MAX_FRAME_DELTA: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KeyAction {
    None,
    Quit,
    Flap(FlapInput),
    Start,
    CycleTheme,
    ToggleLeaderboard,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LeaderboardAction {
    None,
    Close,
    Quit,
    CycleTheme,
}

fn main() -> ExitCode {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    let no_color = cli::no_color_requested(&arguments);
    let command = match cli::parse_args(arguments.iter().cloned()) {
        Ok(command) => command,
        Err(stop) => return cli::report(&stop, no_color),
    };
    let result = match command {
        CliCommand::Update => return update::run(),
        CliCommand::Telemetry(setting) => {
            telemetry::command(setting.map(|setting| setting == TelemetrySetting::On))
                .map_err(Into::into)
                .and_then(|text| write_stdout(&text))
        }
        CliCommand::Version => write_stdout(&format!("{}\n", cli::version_text())),
        // Only a bare `dbird` falls back to its help. WinGet's validation
        // starts every new version that way, without a terminal.
        CliCommand::Run(_) if arguments.is_empty() && !interactive_terminal() => {
            print_help_without_terminal(no_color)
        }
        CliCommand::Run(options) => run_game(options),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("dbird: {error}");
            ExitCode::FAILURE
        }
    }
}

fn interactive_terminal() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

fn print_help_without_terminal(no_color: bool) -> Result<(), Box<dyn Error>> {
    let mut stdout = io::stdout();
    let terminal = stdout.is_terminal();
    cli::write_styled(&mut stdout, &cli::help(), terminal, no_color)?;
    write_stdout("\ndbird needs an interactive terminal to play.\n")
}

fn run_game(options: CliOptions) -> Result<(), Box<dyn Error>> {
    if !interactive_terminal() {
        return Err(io::Error::other("an interactive terminal is required").into());
    }

    let score_store = HighScoreStore::new();
    if options.reset_score {
        score_store.reset()?;
    }
    // Asked before the game takes over the terminal, and only online: offline
    // play never records or sends telemetry.
    let consent = if options.online_username.is_some() {
        telemetry::online_consent()?
    } else {
        None
    };
    let mut online = options
        .online_username
        .as_deref()
        .map(|username| OnlineSession::connect_with_consent(username, consent.clone()))
        .transpose()?;
    let mut recorder = if consent.is_some() {
        RunRecorder::new().ok()
    } else {
        None
    };
    let mut high_score = online.as_ref().map_or_else(
        || score_store.load().min(u64::from(u32::MAX)) as u32,
        OnlineSession::high_score,
    );

    let shutdown = ShutdownSignals::install()?;
    install_panic_hook();
    let mut audio = Audio::new(!options.mute);
    let mut terminal = TerminalSession::enter()?;
    let initial_area: Rect = terminal.terminal_mut().size()?.into();
    let (field_width, field_height) = ui::field_size(initial_area);
    let seed = options.seed.unwrap_or_else(random_seed);
    let mut game = Game::new(field_width, field_height, seed);
    if options.seed.is_some() {
        game.lock_course();
    }
    let mut ui_options = UiOptions {
        ascii: options.ascii,
        color: !options.no_color && !cli::no_color_variable(),
        theme: ThemeState::default(),
    };

    let mut last_loop = Instant::now();
    let mut accumulator = Duration::ZERO;
    let mut was_too_small = !ui::fits(initial_area, &game);
    let mut new_best = false;
    let mut unsaved_best = false;
    let mut save_attempted = false;
    let mut save_warning: Option<String> = None;
    let mut should_quit = false;
    let mut leaderboard_visible = false;
    let mut resume_after_leaderboard = false;
    let mut pending_sounds = VecDeque::new();

    while !should_quit {
        if shutdown.requested() {
            break;
        }

        let frame_started = Instant::now();
        if let Some(session) = online.as_mut() {
            match session.poll() {
                Ok(online_best) => high_score = high_score.max(online_best),
                Err(error) => save_warning = Some(error.to_string()),
            }
        }
        while pending_sounds
            .front()
            .is_some_and(|(play_at, _)| *play_at <= frame_started)
        {
            if let Some((_, sound)) = pending_sounds.pop_front() {
                audio.play(sound);
            }
        }
        let frame_delta = frame_started
            .saturating_duration_since(last_loop)
            .min(MAX_FRAME_DELTA);
        last_loop = frame_started;

        let area: Rect = terminal.terminal_mut().size()?.into();
        let fits = ui::fits(area, &game);
        let score_before_update = game.score;
        let phase_before_update = game.phase;
        if !fits {
            was_too_small = true;
            accumulator = Duration::ZERO;
        } else {
            if was_too_small {
                game.pause();
                was_too_small = false;
                accumulator = Duration::ZERO;
            }

            if matches!(game.phase, Phase::Playing | Phase::Dying) {
                accumulator = accumulator.saturating_add(frame_delta);
                while accumulator >= PHYSICS_STEP {
                    game.update(PHYSICS_STEP.as_secs_f64());
                    accumulator -= PHYSICS_STEP;
                }
            } else {
                accumulator = Duration::ZERO;
            }
        }

        if game.score > score_before_update {
            audio.play(Sound::Point);
        }
        if phase_before_update == Phase::Playing && game.phase == Phase::Dying {
            audio.play(Sound::Hit);
            if game.death_cause() == Some(DeathCause::Pipe) {
                pending_sounds.push_back((frame_started + Duration::from_millis(500), Sound::Die));
            }
            finish_run(&mut recorder, online.as_mut(), &game, RunEnding::Died);
        }
        if phase_before_update == Phase::Dying && game.phase == Phase::GameOver {
            audio.play(Sound::Swoosh);
        }

        if game.score > high_score {
            high_score = game.score;
            new_best = true;
            unsaved_best = true;
            save_attempted = false;
        }

        if game.phase == Phase::GameOver && unsaved_best && !save_attempted {
            save_attempted = true;
            let save_result = if let Some(session) = online.as_mut() {
                session
                    .submit(high_score)
                    .map_err(|error| error.to_string())
            } else {
                score_store
                    .save(u64::from(high_score))
                    .map_err(|error| error.to_string())
            };
            match save_result {
                Ok(()) => unsaved_best = false,
                Err(error) => save_warning = Some(error),
            }
        }

        let tick_progress = accumulator.as_secs_f64() / PHYSICS_STEP.as_secs_f64();
        terminal.terminal_mut().draw(|frame| {
            ui::draw_interpolated(
                frame,
                &game,
                high_score,
                new_best,
                ui_options,
                tick_progress,
            );
            if leaderboard_visible && let Some(session) = online.as_ref() {
                ui::draw_leaderboard(frame, session.view(), ui_options);
            }
        })?;

        let poll_timeout = RENDER_FRAME_TIME.saturating_sub(frame_started.elapsed());
        let mut event_timeout = poll_timeout;
        while event::poll(event_timeout)? {
            event_timeout = Duration::ZERO;
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if leaderboard_visible {
                        match handle_leaderboard_key(key) {
                            LeaderboardAction::Close => {
                                leaderboard_visible = false;
                                if resume_after_leaderboard && game.phase == Phase::Paused {
                                    game.toggle_pause();
                                }
                                resume_after_leaderboard = false;
                            }
                            LeaderboardAction::Quit => {
                                should_quit = true;
                                break;
                            }
                            LeaderboardAction::CycleTheme => ui_options.cycle_theme(),
                            LeaderboardAction::None => {}
                        }
                    } else {
                        match handle_key(key, area, fits, &mut game, &mut new_best) {
                            KeyAction::Quit => {
                                should_quit = true;
                                break;
                            }
                            KeyAction::Flap(input) => {
                                audio.play(Sound::Wing);
                                record_flap(&mut recorder, &game, input);
                            }
                            KeyAction::Start => {
                                pending_sounds.clear();
                                audio.play(Sound::Wing);
                                if let Some(recorder) = recorder.as_mut()
                                    && consent.as_ref().is_some_and(telemetry::Consent::is_current)
                                {
                                    recorder.start();
                                }
                            }
                            KeyAction::CycleTheme => ui_options.cycle_theme(),
                            KeyAction::ToggleLeaderboard => {
                                if let Some(session) = online.as_mut() {
                                    resume_after_leaderboard = game.phase == Phase::Playing;
                                    if resume_after_leaderboard {
                                        game.pause();
                                    }
                                    session.refresh();
                                    leaderboard_visible = true;
                                }
                            }
                            KeyAction::None => {}
                        }
                    }
                }
                Event::Mouse(mouse) if !leaderboard_visible => {
                    if let KeyAction::Flap(input) = handle_mouse(mouse, fits, &mut game) {
                        audio.play(Sound::Wing);
                        record_flap(&mut recorder, &game, input);
                    }
                }
                _ => {}
            }
        }
    }

    // A run still going when the player leaves ends as quit.
    finish_run(&mut recorder, online.as_mut(), &game, RunEnding::Quit);

    if unsaved_best {
        let save_result = if let Some(session) = online.as_mut() {
            session
                .submit(high_score)
                .map_err(|error| error.to_string())
        } else {
            score_store
                .save(u64::from(high_score))
                .map_err(|error| error.to_string())
        };
        match save_result {
            Ok(()) => save_warning = None,
            Err(error) => save_warning = Some(error),
        }
    }

    terminal.restore()?;
    if let Some(error) = save_warning {
        eprintln!("dbird: high score could not be saved: {error}");
    }
    if let Some(session) = online.as_ref()
        && session.view().status == dbird::online::SyncStatus::Queued
    {
        eprintln!("dbird: high score is queued and will sync on the next online run");
    }

    Ok(())
}

fn handle_key(
    key: KeyEvent,
    terminal_area: Rect,
    terminal_fits: bool,
    game: &mut Game,
    new_best: &mut bool,
) -> KeyAction {
    if key.code == KeyCode::Esc
        || matches!(key.code, KeyCode::Char('q' | 'Q'))
        || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
    {
        return KeyAction::Quit;
    }

    if key.code == KeyCode::Enter && key.kind == KeyEventKind::Press {
        if matches!(game.phase, Phase::Ready | Phase::GameOver)
            && ui::can_start_round(terminal_area)
        {
            if game.phase == Phase::GameOver || !terminal_fits {
                let (width, height) = ui::field_size(terminal_area);
                game.restart(width, height);
                *new_best = false;
            }
            if game.start() {
                return KeyAction::Start;
            }
        }
        return KeyAction::None;
    }

    if let KeyCode::Char(character) = key.code
        && character.eq_ignore_ascii_case(&'t')
        && key.kind == KeyEventKind::Press
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return KeyAction::CycleTheme;
    }

    if let KeyCode::Char(character) = key.code
        && character.eq_ignore_ascii_case(&'l')
        && key.kind == KeyEventKind::Press
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return KeyAction::ToggleLeaderboard;
    }

    if !terminal_fits {
        return KeyAction::None;
    }

    match key.code {
        KeyCode::Char(character)
            if key.kind == KeyEventKind::Press && character.eq_ignore_ascii_case(&'p') =>
        {
            game.toggle_pause();
        }
        code => {
            if let Some(input) = flap_input(code)
                && game.flap()
            {
                return KeyAction::Flap(input);
            }
        }
    }

    KeyAction::None
}

/// The flap key behind `code`, if it is one.
fn flap_input(code: KeyCode) -> Option<FlapInput> {
    match code {
        KeyCode::Char(' ') => Some(FlapInput::Space),
        KeyCode::Up => Some(FlapInput::Up),
        KeyCode::Char(character) => match character.to_ascii_lowercase() {
            'w' => Some(FlapInput::W),
            'k' => Some(FlapInput::K),
            _ => None,
        },
        _ => None,
    }
}

fn handle_leaderboard_key(key: KeyEvent) -> LeaderboardAction {
    if matches!(key.code, KeyCode::Char('q' | 'Q'))
        || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
    {
        return LeaderboardAction::Quit;
    }
    if key.code == KeyCode::Esc
        || (matches!(key.code, KeyCode::Char(character) if character.eq_ignore_ascii_case(&'l'))
            && key.kind == KeyEventKind::Press)
    {
        return LeaderboardAction::Close;
    }
    if matches!(key.code, KeyCode::Char(character) if character.eq_ignore_ascii_case(&'t'))
        && key.kind == KeyEventKind::Press
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return LeaderboardAction::CycleTheme;
    }
    LeaderboardAction::None
}

fn handle_mouse(mouse: MouseEvent, terminal_fits: bool, game: &mut Game) -> KeyAction {
    if mouse.kind == MouseEventKind::Down(MouseButton::Left) && terminal_fits && game.flap() {
        return KeyAction::Flap(FlapInput::Click);
    }
    KeyAction::None
}

/// Notes a flap in the run being recorded, when telemetry is on.
fn record_flap(recorder: &mut Option<RunRecorder>, game: &Game, input: FlapInput) {
    if let Some(recorder) = recorder.as_mut() {
        recorder.flap(game.playing_ticks(), input);
    }
}

/// Ends the run being recorded, if any, and hands it to the online session.
fn finish_run(
    recorder: &mut Option<RunRecorder>,
    online: Option<&mut OnlineSession>,
    game: &Game,
    ending: RunEnding,
) {
    if let Some(recorder) = recorder.as_mut()
        && let Some(session) = online
        && let Some(run) = recorder.finish(game.playing_ticks(), game.score, ending)
    {
        session.record_run(run);
    }
}

fn random_seed() -> u64 {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    timestamp ^ u64::from(std::process::id()).rotate_left(32)
}

fn write_stdout(text: &str) -> Result<(), Box<dyn Error>> {
    match io::stdout().lock().write_all(text.as_bytes()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn repeated_key(code: KeyCode) -> KeyEvent {
        let mut key = key(code);
        key.kind = KeyEventKind::Repeat;
        key
    }

    fn mouse(kind: MouseEventKind) -> MouseEvent {
        MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn left_click_flaps_only_during_flight() {
        let mut game = Game::new(80, 20, 7);
        let left_down = mouse(MouseEventKind::Down(MouseButton::Left));

        assert_eq!(handle_mouse(left_down, true, &mut game), KeyAction::None);

        assert!(game.start());
        assert_eq!(
            handle_mouse(left_down, true, &mut game),
            KeyAction::Flap(FlapInput::Click)
        );
    }

    #[test]
    fn every_flap_key_reports_which_input_it_was() {
        let area = Rect::new(0, 0, 82, 26);
        for (code, input) in [
            (KeyCode::Char(' '), FlapInput::Space),
            (KeyCode::Up, FlapInput::Up),
            (KeyCode::Char('w'), FlapInput::W),
            (KeyCode::Char('W'), FlapInput::W),
            (KeyCode::Char('k'), FlapInput::K),
            (KeyCode::Char('K'), FlapInput::K),
        ] {
            let mut game = Game::new(80, 20, 7);
            let mut new_best = false;
            assert!(game.start());
            assert_eq!(
                handle_key(key(code), area, true, &mut game, &mut new_best),
                KeyAction::Flap(input),
                "{code:?}"
            );
        }
        for code in [KeyCode::Enter, KeyCode::Down, KeyCode::Char('j')] {
            assert_eq!(flap_input(code), None, "{code:?}");
        }
    }

    #[test]
    fn a_run_records_flaps_at_their_tick_and_ends_once() {
        let mut game = Game::new(80, 20, 7);
        let mut recorder = Some(RunRecorder::new().expect("recorder"));
        assert!(game.start());
        recorder.as_mut().unwrap().start();
        for _ in 0..30 {
            game.update(dbird::game::FIXED_STEP_SECONDS);
        }
        record_flap(&mut recorder, &game, FlapInput::K);

        let run = recorder
            .as_mut()
            .unwrap()
            .finish(game.playing_ticks(), game.score, RunEnding::Quit)
            .expect("run");
        assert_eq!(run.flaps, vec![(30, FlapInput::K)]);
        assert_eq!(run.duration_ms, 500);
        assert_eq!(run.ending, RunEnding::Quit);

        // Without an online session nothing is handed over, and the recorder
        // has no run left to end twice.
        finish_run(&mut recorder, None, &game, RunEnding::Quit);
        assert!(
            recorder
                .as_mut()
                .unwrap()
                .finish(1, 0, RunEnding::Quit)
                .is_none()
        );
    }

    #[test]
    fn other_mouse_events_and_small_terminals_do_not_flap() {
        let mut game = Game::new(80, 20, 7);
        assert!(game.start());

        assert_eq!(
            handle_mouse(
                mouse(MouseEventKind::Down(MouseButton::Left)),
                false,
                &mut game
            ),
            KeyAction::None
        );
        assert_eq!(
            handle_mouse(
                mouse(MouseEventKind::Down(MouseButton::Right)),
                true,
                &mut game
            ),
            KeyAction::None
        );
        assert_eq!(
            handle_mouse(
                mouse(MouseEventKind::Up(MouseButton::Left)),
                true,
                &mut game
            ),
            KeyAction::None
        );
        assert_eq!(
            handle_mouse(mouse(MouseEventKind::Moved), true, &mut game),
            KeyAction::None
        );
    }

    #[test]
    fn quit_keys_exit_even_when_the_terminal_is_too_small() {
        let mut game = Game::new(80, 20, 7);
        let mut new_best = false;
        let area = Rect::new(0, 0, 20, 10);

        assert_eq!(
            handle_key(key(KeyCode::Esc), area, false, &mut game, &mut new_best),
            KeyAction::Quit
        );
        assert_eq!(
            handle_key(
                key(KeyCode::Char('q')),
                area,
                false,
                &mut game,
                &mut new_best
            ),
            KeyAction::Quit
        );
    }

    #[test]
    fn only_enter_starts_and_pause_key_toggles() {
        let mut game = Game::new(80, 20, 7);
        let mut new_best = false;
        let area = Rect::new(0, 0, 82, 26);

        handle_key(
            key(KeyCode::Char(' ')),
            area,
            true,
            &mut game,
            &mut new_best,
        );
        handle_key(key(KeyCode::Up), area, true, &mut game, &mut new_best);
        handle_key(
            key(KeyCode::Char('r')),
            area,
            true,
            &mut game,
            &mut new_best,
        );
        assert_eq!(game.phase, Phase::Ready);

        assert_eq!(
            handle_key(key(KeyCode::Enter), area, true, &mut game, &mut new_best),
            KeyAction::Start
        );
        assert_eq!(game.phase, Phase::Playing);

        handle_key(
            key(KeyCode::Char('p')),
            area,
            true,
            &mut game,
            &mut new_best,
        );
        assert_eq!(game.phase, Phase::Paused);

        handle_key(
            key(KeyCode::Char(' ')),
            area,
            true,
            &mut game,
            &mut new_best,
        );
        assert_eq!(game.phase, Phase::Paused);

        handle_key(
            key(KeyCode::Char('p')),
            area,
            true,
            &mut game,
            &mut new_best,
        );
        assert_eq!(game.phase, Phase::Playing);
    }

    #[test]
    fn gameplay_keys_are_ignored_while_terminal_is_too_small() {
        let mut game = Game::new(80, 20, 7);
        let mut new_best = false;

        handle_key(
            key(KeyCode::Char(' ')),
            Rect::new(0, 0, 20, 10),
            false,
            &mut game,
            &mut new_best,
        );

        assert_eq!(game.phase, Phase::Ready);
    }

    #[test]
    fn theme_key_works_in_every_phase_and_even_in_the_resize_screen() {
        for (phase, terminal_fits) in [
            (Phase::Ready, true),
            (Phase::Playing, true),
            (Phase::Paused, true),
            (Phase::Dying, true),
            (Phase::GameOver, true),
            (Phase::Ready, false),
        ] {
            let mut game = Game::new(80, 20, 7);
            game.phase = phase;
            game.score = 12;
            let mut new_best = true;
            let before = (game.phase, game.score, game.bird_y, game.bird_velocity);

            assert_eq!(
                handle_key(
                    key(KeyCode::Char('t')),
                    Rect::new(0, 0, 82, 26),
                    terminal_fits,
                    &mut game,
                    &mut new_best,
                ),
                KeyAction::CycleTheme
            );
            assert_eq!(
                (game.phase, game.score, game.bird_y, game.bird_velocity),
                before
            );
            assert!(new_best);

            assert_eq!(
                handle_key(
                    repeated_key(KeyCode::Char('t')),
                    Rect::new(0, 0, 82, 26),
                    terminal_fits,
                    &mut game,
                    &mut new_best,
                ),
                KeyAction::None
            );
        }

        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            let mut game = Game::new(80, 20, 7);
            let mut new_best = false;
            assert_eq!(
                handle_key(
                    KeyEvent::new(KeyCode::Char('t'), modifiers),
                    Rect::new(0, 0, 82, 26),
                    true,
                    &mut game,
                    &mut new_best,
                ),
                KeyAction::None
            );
        }

        let mut game = Game::new(80, 20, 7);
        let mut new_best = false;
        assert_eq!(
            handle_key(
                KeyEvent::new(KeyCode::Char('T'), KeyModifiers::SHIFT),
                Rect::new(0, 0, 82, 26),
                true,
                &mut game,
                &mut new_best,
            ),
            KeyAction::CycleTheme
        );
    }

    #[test]
    fn leaderboard_key_is_explicit_and_available_without_starting_a_round() {
        let mut game = Game::new(80, 20, 7);
        let mut new_best = false;
        let area = Rect::new(0, 0, 82, 26);

        assert_eq!(
            handle_key(
                key(KeyCode::Char('l')),
                area,
                true,
                &mut game,
                &mut new_best,
            ),
            KeyAction::ToggleLeaderboard
        );
        assert_eq!(game.phase, Phase::Ready);
        assert_eq!(
            handle_key(
                repeated_key(KeyCode::Char('l')),
                area,
                true,
                &mut game,
                &mut new_best,
            ),
            KeyAction::None
        );
        assert_eq!(
            handle_key(
                KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
                area,
                true,
                &mut game,
                &mut new_best,
            ),
            KeyAction::None
        );
    }

    #[test]
    fn leaderboard_overlay_has_close_quit_and_theme_keys() {
        assert_eq!(
            handle_leaderboard_key(key(KeyCode::Esc)),
            LeaderboardAction::Close
        );
        assert_eq!(
            handle_leaderboard_key(key(KeyCode::Char('L'))),
            LeaderboardAction::Close
        );
        assert_eq!(
            handle_leaderboard_key(key(KeyCode::Char('q'))),
            LeaderboardAction::Quit
        );
        assert_eq!(
            handle_leaderboard_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            LeaderboardAction::Quit
        );
        assert_eq!(
            handle_leaderboard_key(key(KeyCode::Char('t'))),
            LeaderboardAction::CycleTheme
        );
        assert_eq!(
            handle_leaderboard_key(key(KeyCode::Enter)),
            LeaderboardAction::None
        );
    }

    #[test]
    fn enter_retry_can_adopt_a_smaller_but_still_playable_terminal() {
        let mut game = Game::new(100, 30, 7);
        game.phase = Phase::GameOver;
        let mut new_best = true;

        handle_key(
            key(KeyCode::Enter),
            Rect::new(0, 0, 80, 24),
            false,
            &mut game,
            &mut new_best,
        );

        assert_eq!((game.width, game.height), (20, 18));
        assert_eq!(game.phase, Phase::Playing);
        assert!(!new_best);
    }

    #[test]
    fn repeated_space_and_enter_cannot_restart_a_dead_round() {
        let mut game = Game::new(80, 20, 7);
        game.phase = Phase::GameOver;
        let original_pipes = game.pipes.clone();
        let mut new_best = true;
        let area = Rect::new(0, 0, 82, 26);

        handle_key(
            repeated_key(KeyCode::Char(' ')),
            area,
            true,
            &mut game,
            &mut new_best,
        );
        handle_key(
            repeated_key(KeyCode::Enter),
            area,
            true,
            &mut game,
            &mut new_best,
        );

        assert_eq!(game.phase, Phase::GameOver);
        assert_eq!(game.pipes, original_pipes);
        assert!(new_best);
    }

    #[test]
    fn enter_press_retries_and_r_never_restarts() {
        let mut game = Game::new(80, 20, 7);
        game.phase = Phase::GameOver;
        game.score = 12;
        let mut new_best = true;
        let area = Rect::new(0, 0, 82, 26);

        handle_key(
            key(KeyCode::Char('r')),
            area,
            true,
            &mut game,
            &mut new_best,
        );
        assert_eq!(game.phase, Phase::GameOver);
        assert_eq!(game.score, 12);

        handle_key(key(KeyCode::Enter), area, true, &mut game, &mut new_best);
        assert_eq!(game.phase, Phase::Playing);
        assert_eq!(game.score, 0);
        assert!(!new_best);
    }

    #[test]
    fn offscreen_flaps_are_ignored_without_a_wing_action() {
        let mut game = Game::new(80, 20, 7);
        game.start();
        game.bird_y = -1.0;
        game.bird_velocity = 2.0;
        let mut new_best = false;

        assert_eq!(
            handle_key(
                key(KeyCode::Char(' ')),
                Rect::new(0, 0, 82, 26),
                true,
                &mut game,
                &mut new_best,
            ),
            KeyAction::None
        );
        assert_eq!(game.bird_velocity, 2.0);
    }

    #[test]
    fn no_gameplay_key_can_skip_the_dying_animation() {
        let mut game = Game::new(80, 20, 7);
        game.phase = Phase::Dying;
        let mut new_best = false;
        let area = Rect::new(0, 0, 82, 26);

        for code in [
            KeyCode::Enter,
            KeyCode::Char(' '),
            KeyCode::Char('p'),
            KeyCode::Char('r'),
        ] {
            assert_eq!(
                handle_key(key(code), area, true, &mut game, &mut new_best),
                KeyAction::None
            );
            assert_eq!(game.phase, Phase::Dying);
        }
    }
}
