//! Opt-in gameplay telemetry for online games.
//!
//! Nothing here runs offline. The first online game asks the player once
//! whether to share telemetry, and the answer is kept in `telemetry.json` in
//! dbird's state directory; `DO_NOT_TRACK` overrides it. While sharing is on,
//! a [`RunRecorder`] turns each run into a [`Run`], which the online session
//! queues next to the player's profile and sends from its background thread.

use std::collections::VecDeque;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::storage::{atomic_write, state_file_path};

const CHOICE_FILE: &str = "telemetry.json";
const CHOICE_VERSION: u8 = 1;
const QUEUE_VERSION: u8 = 1;
/// The game's fixed simulation rate; flap ticks and durations count these.
const TICKS_PER_SECOND: u64 = 60;
/// Flaps kept per run, about an hour of play. The service accepts no more.
pub const MAX_FLAPS: usize = 10_000;
/// Unsent runs kept per player; the oldest are dropped beyond this.
const MAX_QUEUED_RUNS: usize = 500;
const ID_BYTES: usize = 16;

const QUESTION: &str = "\
Share gameplay telemetry with dbird's developer?

For each run in an online game, dbird would send when it started, how long it
lasted, its score and how it ended, every flap with the key or mouse button
behind it, and the dbird version and operating system, linked to your online
username. The leaderboard service adds your country and never stores your IP
address. Offline play sends nothing, and the leaderboard works either way.
Change your answer any time with `dbird telemetry on` or `dbird telemetry off`.

";
const PROMPT: &str = "Share telemetry? [y/N] ";

/// The input behind a flap.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FlapInput {
    Space,
    Up,
    W,
    K,
    Click,
}

/// How a run ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunEnding {
    /// The bird hit a pipe or the ground.
    Died,
    /// The player quit in the middle of the run.
    Quit,
}

/// One run, exactly as it is sent to the leaderboard service.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Run {
    /// Random, so the service stores a retried upload only once.
    pub id: String,
    /// Random per launch of the game, shared by that launch's runs.
    pub session_id: String,
    /// Unix seconds when the run started.
    pub started_at: u64,
    /// Active play only: pauses and the dying animation don't count.
    pub duration_ms: u64,
    pub score: u32,
    pub ending: RunEnding,
    /// `(tick, input)` for every flap, ticks counted from the run's start.
    pub flaps: Vec<(u64, FlapInput)>,
    pub version: String,
    pub os: String,
}

/// Collects the run in progress. It exists only while telemetry is on.
#[derive(Debug)]
pub struct RunRecorder {
    session_id: String,
    current: Option<RunInProgress>,
}

#[derive(Debug)]
struct RunInProgress {
    id: String,
    started_at: u64,
    flaps: Vec<(u64, FlapInput)>,
}

impl RunRecorder {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            session_id: random_id()?,
            current: None,
        })
    }

    /// A round has started.
    pub fn start(&mut self) {
        // Without an ID the service can't deduplicate retries, so a run whose
        // ID can't be generated is skipped rather than sent.
        self.current = random_id().ok().map(|id| RunInProgress {
            id,
            started_at: unix_seconds(),
            flaps: Vec::new(),
        });
    }

    /// The bird flapped `tick` ticks into the run.
    pub fn flap(&mut self, tick: u64, input: FlapInput) {
        if let Some(run) = self.current.as_mut()
            && run.flaps.len() < MAX_FLAPS
        {
            run.flaps.push((tick, input));
        }
    }

    /// Ends the run in progress after `ticks` ticks of play, if there is one.
    pub fn finish(&mut self, ticks: u64, score: u32, ending: RunEnding) -> Option<Run> {
        let run = self.current.take()?;
        Some(Run {
            id: run.id,
            session_id: self.session_id.clone(),
            started_at: run.started_at,
            duration_ms: ticks.saturating_mul(1000) / TICKS_PER_SECOND,
            score,
            ending,
            flaps: run.flaps,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            os: env::consts::OS.to_owned(),
        })
    }
}

fn random_id() -> io::Result<String> {
    let mut bytes = [0_u8; ID_BYTES];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Runs waiting to be sent, kept in a file so they outlive the game.
#[derive(Debug)]
pub(crate) struct RunQueue {
    path: PathBuf,
    runs: VecDeque<Run>,
}

#[derive(Deserialize, Serialize)]
struct QueueDocument {
    version: u8,
    runs: VecDeque<Run>,
}

impl RunQueue {
    /// Loads a queue, starting empty when the file is missing or damaged:
    /// unsent telemetry is never worth stopping the game for.
    pub(crate) fn load(path: PathBuf) -> Self {
        let runs = fs::read(&path)
            .ok()
            .and_then(|document| serde_json::from_slice::<QueueDocument>(&document).ok())
            .filter(|document| document.version == QUEUE_VERSION)
            .map(|document| document.runs)
            .unwrap_or_default();
        Self { path, runs }
    }

    pub(crate) fn len(&self) -> usize {
        self.runs.len()
    }

    pub(crate) fn front(&self) -> Option<&Run> {
        self.runs.front()
    }

    /// Adds a run and saves the queue. The run stays queued in memory even
    /// when saving fails.
    pub(crate) fn push(&mut self, run: Run) -> io::Result<()> {
        self.runs.push_back(run);
        while self.runs.len() > MAX_QUEUED_RUNS {
            self.runs.pop_front();
        }
        self.save()
    }

    /// Drops the run with this ID and saves the queue.
    pub(crate) fn remove(&mut self, id: &str) -> io::Result<()> {
        self.runs.retain(|run| run.id != id);
        self.save()
    }

    fn save(&self) -> io::Result<()> {
        if self.runs.is_empty() {
            return match fs::remove_file(&self.path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        let mut document = serde_json::to_vec(&QueueDocument {
            version: QUEUE_VERSION,
            runs: self.runs.clone(),
        })
        .map_err(io::Error::other)?;
        document.push(b'\n');
        atomic_write(&self.path, &document)
    }
}

/// Whether `DO_NOT_TRACK` asks for nothing to be shared: it is set to
/// anything but an empty value, `0` or `false`.
pub fn do_not_track() -> bool {
    do_not_track_value(env::var_os("DO_NOT_TRACK").as_deref())
}

fn do_not_track_value(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| {
        let value = value.to_string_lossy();
        let value = value.trim();
        !(value.is_empty() || value == "0" || value.eq_ignore_ascii_case("false"))
    })
}

#[derive(Deserialize, Serialize)]
struct ChoiceDocument {
    version: u8,
    share: bool,
}

fn choice_path() -> Option<PathBuf> {
    state_file_path(CHOICE_FILE)
}

/// The saved answer, or `None` before the player has given one.
fn load_choice(path: &Path) -> io::Result<Option<bool>> {
    match fs::read(path) {
        Ok(document) => serde_json::from_slice::<ChoiceDocument>(&document)
            .ok()
            .filter(|choice| choice.version == CHOICE_VERSION)
            .map(|choice| Some(choice.share))
            .ok_or_else(|| {
                io::Error::other(format!(
                    "telemetry choice `{}` is malformed; replace it with \
                     `dbird telemetry on` or `dbird telemetry off`",
                    path.display()
                ))
            }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!(
                "telemetry choice `{}` could not be read: {error}",
                path.display()
            ),
        )),
    }
}

fn save_choice(path: &Path, share: bool) -> io::Result<()> {
    let mut document = serde_json::to_vec(&ChoiceDocument {
        version: CHOICE_VERSION,
        share,
    })
    .map_err(io::Error::other)?;
    document.push(b'\n');
    atomic_write(path, &document).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "telemetry choice `{}` could not be saved: {error}",
                path.display()
            ),
        )
    })
}

/// Decides whether this online game shares telemetry, asking the player the
/// first time. Call it before the game takes over the terminal.
pub fn online_consent() -> io::Result<bool> {
    decide(
        do_not_track(),
        choice_path().as_deref(),
        &mut io::stdin().lock(),
        &mut io::stdout(),
    )
}

fn decide(
    do_not_track: bool,
    path: Option<&Path>,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> io::Result<bool> {
    if do_not_track {
        return Ok(false);
    }
    // With nowhere to keep the answer, don't ask a question every launch.
    let Some(path) = path else {
        return Ok(false);
    };
    if let Some(share) = load_choice(path)? {
        return Ok(share);
    }
    match ask(input, output)? {
        Some(share) => {
            save_choice(path, share)?;
            Ok(share)
        }
        // Input ended without an answer: share nothing and ask next time.
        None => Ok(false),
    }
}

/// Asks the question until it gets an answer; `None` if input ends first.
fn ask(input: &mut impl BufRead, output: &mut impl Write) -> io::Result<Option<bool>> {
    output.write_all(QUESTION.as_bytes())?;
    loop {
        output.write_all(PROMPT.as_bytes())?;
        output.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            output.write_all(b"\n")?;
            return Ok(None);
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(Some(true)),
            "" | "n" | "no" => return Ok(Some(false)),
            _ => output.write_all(b"Please answer y or n.\n")?,
        }
    }
}

/// `dbird telemetry [on|off]`: shows or changes the saved answer and returns
/// what to print. Turning telemetry off also deletes unsent runs.
pub fn command(setting: Option<bool>) -> io::Result<String> {
    let path =
        choice_path().ok_or_else(|| io::Error::other("telemetry needs a user state directory"))?;
    let mut text = match setting {
        None => match load_choice(&path)? {
            Some(true) => "Telemetry is on: online games share gameplay telemetry.".to_owned(),
            Some(false) => "Telemetry is off: nothing is shared.".to_owned(),
            None => "Telemetry hasn't been chosen yet: the next online game asks first.".to_owned(),
        },
        Some(true) => {
            save_choice(&path, true)?;
            "Telemetry is on: online games share gameplay telemetry.".to_owned()
        }
        Some(false) => {
            save_choice(&path, false)?;
            let deleted = crate::online::delete_queued_runs()?;
            match deleted {
                0 => "Telemetry is off: nothing is shared.".to_owned(),
                1 => {
                    "Telemetry is off: nothing is shared, and 1 unsent run was deleted.".to_owned()
                }
                count => format!(
                    "Telemetry is off: nothing is shared, and {count} unsent runs were deleted."
                ),
            }
        }
    };
    text.push('\n');
    if do_not_track() {
        text.push_str("DO_NOT_TRACK is set, so nothing is shared while it is.\n");
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game::FIXED_STEP_SECONDS;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let sequence = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "dbird-telemetry-test-{}-{sequence}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir(&path).expect("create test directory");
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_run(id: &str) -> Run {
        Run {
            id: id.to_owned(),
            session_id: "2".repeat(32),
            started_at: 1_765_000_000,
            duration_ms: 4_250,
            score: 3,
            ending: RunEnding::Died,
            flaps: vec![(12, FlapInput::Space), (40, FlapInput::Click)],
            version: "1.4.0".into(),
            os: "macos".into(),
        }
    }

    fn answer(input: &str) -> (Option<bool>, String) {
        let mut output = Vec::new();
        let answer = ask(&mut input.as_bytes(), &mut output).expect("ask");
        (answer, String::from_utf8(output).expect("utf-8 prompt"))
    }

    #[test]
    fn ticks_match_the_games_fixed_step() {
        assert_eq!(1.0 / TICKS_PER_SECOND as f64, FIXED_STEP_SECONDS);
    }

    #[test]
    fn a_recorded_run_carries_its_flaps_inputs_and_play_time() {
        let mut recorder = RunRecorder::new().expect("recorder");
        recorder.flap(1, FlapInput::Space);
        assert!(recorder.finish(5, 0, RunEnding::Quit).is_none());

        recorder.start();
        recorder.flap(0, FlapInput::Space);
        recorder.flap(30, FlapInput::Up);
        recorder.flap(61, FlapInput::W);
        recorder.flap(90, FlapInput::K);
        recorder.flap(120, FlapInput::Click);
        let run = recorder
            .finish(255, 4, RunEnding::Died)
            .expect("finished run");

        assert_eq!(run.duration_ms, 4_250);
        assert_eq!(run.score, 4);
        assert_eq!(run.ending, RunEnding::Died);
        assert_eq!(
            run.flaps,
            vec![
                (0, FlapInput::Space),
                (30, FlapInput::Up),
                (61, FlapInput::W),
                (90, FlapInput::K),
                (120, FlapInput::Click),
            ]
        );
        assert_eq!(run.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(run.os, env::consts::OS);
        assert!(run.started_at > 1_700_000_000);
        assert!(recorder.finish(300, 4, RunEnding::Quit).is_none());

        recorder.start();
        let next = recorder.finish(60, 0, RunEnding::Quit).expect("second run");
        assert_eq!(next.session_id, run.session_id, "one launch, one session");
        assert_ne!(next.id, run.id, "every run has its own ID");
        assert_eq!((next.id.len(), next.session_id.len()), (32, 32));
        assert!(next.flaps.is_empty());
    }

    #[test]
    fn a_run_keeps_at_most_the_flaps_the_service_accepts() {
        let mut recorder = RunRecorder::new().expect("recorder");
        recorder.start();
        for tick in 0..(MAX_FLAPS as u64 + 5) {
            recorder.flap(tick, FlapInput::Space);
        }
        let run = recorder.finish(1, 0, RunEnding::Died).expect("run");
        assert_eq!(run.flaps.len(), MAX_FLAPS);
        assert_eq!(
            run.flaps.last(),
            Some(&(MAX_FLAPS as u64 - 1, FlapInput::Space))
        );
    }

    #[test]
    fn runs_are_sent_in_the_shape_the_service_validates() {
        let json = serde_json::to_value(sample_run(&"1".repeat(32))).expect("encode run");
        assert_eq!(
            json,
            serde_json::json!({
                "id": "1".repeat(32),
                "session_id": "2".repeat(32),
                "started_at": 1_765_000_000_u64,
                "duration_ms": 4_250,
                "score": 3,
                "ending": "died",
                "flaps": [[12, "space"], [40, "click"]],
                "version": "1.4.0",
                "os": "macos",
            })
        );
        for (input, name) in [
            (FlapInput::Space, "space"),
            (FlapInput::Up, "up"),
            (FlapInput::W, "w"),
            (FlapInput::K, "k"),
            (FlapInput::Click, "click"),
        ] {
            assert_eq!(serde_json::to_value(input).unwrap(), name);
        }
        assert_eq!(serde_json::to_value(RunEnding::Quit).unwrap(), "quit");
    }

    #[test]
    fn do_not_track_is_any_value_but_empty_zero_or_false() {
        for value in ["1", "true", "yes", " 1 "] {
            assert!(do_not_track_value(Some(OsStr::new(value))), "{value:?}");
        }
        for value in ["", "0", "false", "FALSE", " "] {
            assert!(!do_not_track_value(Some(OsStr::new(value))), "{value:?}");
        }
        assert!(!do_not_track_value(None));
    }

    #[test]
    fn the_question_accepts_yes_no_and_the_default() {
        for (input, expected) in [
            ("y\n", Some(true)),
            ("YES\n", Some(true)),
            ("n\n", Some(false)),
            ("no\n", Some(false)),
            ("\n", Some(false)),
            ("maybe\ny\n", Some(true)),
            ("", None),
            ("maybe\n", None),
        ] {
            assert_eq!(answer(input).0, expected, "{input:?}");
        }

        let (_, shown) = answer("maybe\nn\n");
        assert!(shown.starts_with(QUESTION));
        assert!(QUESTION.lines().all(|line| line.len() <= 80));
        let words = QUESTION.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words.contains("never stores your IP address"));
        assert!(words.contains("Offline play sends nothing"));
        assert_eq!(shown.matches(PROMPT).count(), 2);
        assert_eq!(shown.matches("Please answer y or n.").count(), 1);
    }

    #[test]
    fn the_first_online_game_asks_once_and_remembers() {
        let directory = TestDirectory::new();
        let path = directory.0.join(CHOICE_FILE);
        let mut output = Vec::new();

        assert!(decide(false, Some(&path), &mut "y\n".as_bytes(), &mut output).unwrap());
        assert_eq!(load_choice(&path).unwrap(), Some(true));

        output.clear();
        assert!(decide(false, Some(&path), &mut "n\n".as_bytes(), &mut output).unwrap());
        assert!(output.is_empty(), "a saved answer isn't asked again");

        save_choice(&path, false).unwrap();
        assert!(!decide(false, Some(&path), &mut "y\n".as_bytes(), &mut output).unwrap());
        assert!(output.is_empty());
    }

    #[test]
    fn do_not_track_and_a_missing_answer_share_nothing() {
        let directory = TestDirectory::new();
        let path = directory.0.join(CHOICE_FILE);
        let mut output = Vec::new();

        save_choice(&path, true).unwrap();
        assert!(!decide(true, Some(&path), &mut "y\n".as_bytes(), &mut output).unwrap());
        assert!(output.is_empty(), "DO_NOT_TRACK skips the question");

        fs::remove_file(&path).unwrap();
        assert!(!decide(false, Some(&path), &mut "".as_bytes(), &mut output).unwrap());
        assert_eq!(load_choice(&path).unwrap(), None, "ask again next time");

        output.clear();
        assert!(!decide(false, None, &mut "y\n".as_bytes(), &mut output).unwrap());
        assert!(
            output.is_empty(),
            "nowhere to keep the answer, so no question"
        );
    }

    #[test]
    fn a_damaged_choice_is_an_error_that_says_how_to_fix_it() {
        let directory = TestDirectory::new();
        let path = directory.0.join(CHOICE_FILE);
        for document in [&b"not json"[..], br#"{"version":2,"share":true}"#] {
            fs::write(&path, document).unwrap();
            let error = load_choice(&path).expect_err("damaged choice");
            assert!(error.to_string().contains("dbird telemetry on"), "{error}");
            let error = decide(false, Some(&path), &mut "y\n".as_bytes(), &mut Vec::new())
                .expect_err("no question over a damaged choice");
            assert!(error.to_string().contains("malformed"), "{error}");
        }
    }

    #[test]
    fn the_queue_survives_a_restart_and_forgets_sent_runs() {
        let directory = TestDirectory::new();
        let path = directory.0.join("bird.runs.json");
        let mut queue = RunQueue::load(path.clone());
        assert_eq!(queue.len(), 0);

        queue.push(sample_run("a")).unwrap();
        queue.push(sample_run("b")).unwrap();
        let mut reloaded = RunQueue::load(path.clone());
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded.front().map(|run| run.id.as_str()), Some("a"));

        reloaded.remove("a").unwrap();
        assert_eq!(RunQueue::load(path.clone()).front(), Some(&sample_run("b")));

        reloaded.remove("b").unwrap();
        assert!(!path.exists(), "an empty queue leaves no file behind");
    }

    #[test]
    fn the_queue_is_bounded_and_a_damaged_one_starts_empty() {
        let directory = TestDirectory::new();
        let path = directory.0.join("bird.runs.json");
        let mut queue = RunQueue::load(path.clone());
        for index in 0..(MAX_QUEUED_RUNS + 2) {
            queue.push(sample_run(&index.to_string())).unwrap();
        }
        let reloaded = RunQueue::load(path.clone());
        assert_eq!(reloaded.len(), MAX_QUEUED_RUNS);
        assert_eq!(reloaded.front().map(|run| run.id.as_str()), Some("2"));

        fs::write(&path, b"{").unwrap();
        assert_eq!(RunQueue::load(path).len(), 0);
    }
}
