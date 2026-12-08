//! Opt-in gameplay telemetry for online games.
//!
//! Nothing here runs offline. The first online game asks the player once
//! whether to share telemetry, and the answer is kept in `telemetry.json` in
//! dbird's state directory; `DO_NOT_TRACK` overrides it. While sharing is on,
//! a [`RunRecorder`] turns each run into a [`Run`], which the online session
//! queues next to the player's profile and sends from its background thread.

use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::storage::{atomic_write, state_file_path};

const CHOICE_FILE: &str = "telemetry.json";
const CHOICE_VERSION: u8 = 1;
const QUEUE_EXTENSION: &str = "runs";
/// The game's fixed simulation rate; flap ticks and durations count these.
const TICKS_PER_SECOND: u64 = 60;
/// Flaps kept per run, about an hour of play. The service accepts no more.
pub const MAX_FLAPS: usize = 10_000;
/// Unsent runs kept per player; the oldest are dropped beyond this.
const MAX_QUEUED_RUNS: usize = 500;
const ID_BYTES: usize = 16;

const QUESTION: &str = "\
Share gameplay telemetry with your leaderboard service?

For each online run, dbird sends its start time, play time, score and ending,
up to 10,000 flaps with their ticks and keys or clicks, the dbird version and
operating system, and random run and launch IDs. Your leaderboard service
gets those records with your online username. The official service adds the
country of the upload, keeps records for a year after receipt and never
stores your IP address. Offline play sends nothing, and the leaderboard
works either way.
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

fn valid_id(id: &str) -> bool {
    id.len() == 2 * ID_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Runs waiting to be sent, stored individually so concurrent games don't
/// overwrite each other's runs or rewrite the whole queue on every update.
#[derive(Clone, Debug)]
pub(crate) struct RunQueue {
    directory: PathBuf,
    consent: Consent,
    endpoint_key: String,
}

impl RunQueue {
    pub(crate) fn new(profile_path: &Path, consent: Consent, endpoint: &str) -> Self {
        // Keep retries tied to the server the player used to record them.
        let digest = ring::digest::digest(&ring::digest::SHA256, endpoint.as_bytes());
        let endpoint_key = digest
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self {
            directory: profile_path.with_extension(QUEUE_EXTENSION),
            consent,
            endpoint_key,
        }
    }

    pub(crate) fn push(&self, run: &Run) -> io::Result<()> {
        let _lock = lock_choice(&self.consent.path)?;
        if !self.consent.is_current() {
            return Ok(());
        }
        if !valid_id(&run.id) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid run ID"));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = self.directory.join(format!(
            "{}-{now:039}-{}-{}.json",
            self.consent.generation, self.endpoint_key, run.id
        ));
        let paths = self.paths()?;
        for expired in paths
            .iter()
            .take(paths.len().saturating_sub(MAX_QUEUED_RUNS - 1))
        {
            remove_file(expired)?;
        }
        let document = serde_json::to_vec(run).map_err(io::Error::other)?;
        atomic_write(&path, &document)
    }

    pub(crate) fn next(&self) -> io::Result<Option<(PathBuf, Run)>> {
        let _lock = lock_choice(&self.consent.path)?;
        if !self.consent.is_current() {
            return Ok(None);
        }
        for path in self.paths()? {
            let endpoint_key = path
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|name| name.split('-').nth(2));
            if endpoint_key != Some(self.endpoint_key.as_str()) {
                continue;
            }
            let document = fs::read(&path)?;
            if let Ok(run) = serde_json::from_slice::<Run>(&document) {
                return Ok(Some((path, run)));
            }
            remove_file(&path)?;
        }
        Ok(None)
    }

    pub(crate) fn is_current(&self) -> bool {
        self.consent.is_current()
    }

    pub(crate) fn remove(&self, path: &Path) -> io::Result<()> {
        let _lock = lock_choice(&self.consent.path)?;
        remove_file(path)
    }

    fn paths(&self) -> io::Result<Vec<PathBuf>> {
        let prefix = format!("{}-", self.consent.generation);
        let mut paths = Vec::new();
        for entry in read_directory(&self.directory)? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".json"))
            {
                paths.push(entry.path());
            }
        }
        paths.sort_unstable();
        Ok(paths)
    }
}

fn read_directory(path: &Path) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
    match fs::read_dir(path) {
        Ok(entries) => Ok(Some(entries).into_iter().flatten()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None.into_iter().flatten()),
        Err(error) => Err(error),
    }
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn delete_queued_runs(choice_path: &Path) -> io::Result<usize> {
    let directory = choice_path.with_file_name("online");
    let mut deleted = 0;
    for entry in read_directory(&directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() && path.extension() == Some(OsStr::new(QUEUE_EXTENSION)) {
            for run in read_directory(&path)? {
                let run = run?;
                if run.file_type()?.is_file() && run.path().extension() == Some(OsStr::new("json"))
                {
                    deleted += 1;
                }
            }
            fs::remove_dir_all(path)?;
        }
    }
    Ok(deleted)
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

#[derive(Debug, Deserialize, Serialize)]
struct ChoiceDocument {
    version: u8,
    share: bool,
    generation: Option<String>,
}

/// Permission granted by one opt-in. A later opt-out invalidates every game
/// using this grant, even if the player opts in again before it exits.
#[derive(Clone, Debug)]
pub struct Consent {
    path: PathBuf,
    generation: String,
}

impl Consent {
    fn from_choice(path: &Path, choice: ChoiceDocument) -> Option<Self> {
        Some(Self {
            path: path.to_owned(),
            generation: choice.generation?,
        })
    }

    pub fn is_current(&self) -> bool {
        load_choice(&self.path)
            .ok()
            .flatten()
            .and_then(|choice| choice.generation)
            .is_some_and(|generation| generation == self.generation)
    }
}

/// Serializes changes to consent and individual queue files across processes.
/// Dropping the file releases the lock. No network request holds it.
fn lock_choice(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

fn choice_path() -> Option<PathBuf> {
    state_file_path(CHOICE_FILE)
}

/// The saved answer, or `None` before the player has given one.
fn load_choice(path: &Path) -> io::Result<Option<ChoiceDocument>> {
    match fs::read(path) {
        Ok(document) => serde_json::from_slice::<ChoiceDocument>(&document)
            .ok()
            .filter(|choice| {
                choice.version == CHOICE_VERSION
                    && match &choice.generation {
                        Some(id) => choice.share && valid_id(id),
                        None => !choice.share,
                    }
            })
            .map(Some)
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

fn save_choice(path: &Path, share: bool) -> io::Result<ChoiceDocument> {
    let choice = ChoiceDocument {
        version: CHOICE_VERSION,
        share,
        generation: share.then(random_id).transpose()?,
    };
    let mut document = serde_json::to_vec(&choice).map_err(io::Error::other)?;
    document.push(b'\n');
    atomic_write(path, &document).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "telemetry choice `{}` could not be saved: {error}",
                path.display()
            ),
        )
    })?;
    Ok(choice)
}

/// Decides whether this online game shares telemetry, asking the player the
/// first time. Call it before the game takes over the terminal.
pub fn online_consent() -> io::Result<Option<Consent>> {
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
) -> io::Result<Option<Consent>> {
    if do_not_track {
        return Ok(None);
    }
    // With nowhere to keep the answer, don't ask a question every launch.
    let Some(path) = path else {
        return Ok(None);
    };
    if let Some(choice) = load_choice(path)? {
        return Ok(Consent::from_choice(path, choice));
    }
    let Some(share) = ask(input, output)? else {
        // Input ended without an answer: share nothing and ask next time.
        return Ok(None);
    };
    let _lock = lock_choice(path)?;
    // Another game or a telemetry command may have saved an answer while
    // the player was at the prompt.
    let choice = match load_choice(path)? {
        Some(choice) => choice,
        None => save_choice(path, share)?,
    };
    // A player who answered no never joins a concurrently opted-in launch.
    Ok(if share {
        Consent::from_choice(path, choice)
    } else {
        None
    })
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
        None => match load_choice(&path)?.map(|choice| choice.share) {
            Some(true) => "Telemetry is on: online games share gameplay telemetry.".to_owned(),
            Some(false) => "Telemetry is off: nothing is shared.".to_owned(),
            None => "Telemetry hasn't been chosen yet: the next online game asks first.".to_owned(),
        },
        Some(true) => {
            let _lock = lock_choice(&path)?;
            if !matches!(load_choice(&path), Ok(Some(choice)) if choice.share) {
                save_choice(&path, true)?;
            }
            "Telemetry is on: online games share gameplay telemetry.".to_owned()
        }
        Some(false) => {
            let _lock = lock_choice(&path)?;
            save_choice(&path, false)?;
            let deleted = delete_queued_runs(&path)?;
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
pub(crate) fn test_consent(directory: &Path) -> Consent {
    let path = directory.join(CHOICE_FILE);
    let choice = save_choice(&path, true).unwrap();
    Consent::from_choice(&path, choice).unwrap()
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

        assert!(
            decide(false, Some(&path), &mut "y\n".as_bytes(), &mut output)
                .unwrap()
                .is_some()
        );
        assert!(load_choice(&path).unwrap().unwrap().share);

        output.clear();
        assert!(
            decide(false, Some(&path), &mut "n\n".as_bytes(), &mut output)
                .unwrap()
                .is_some()
        );
        assert!(output.is_empty(), "a saved answer isn't asked again");

        save_choice(&path, false).unwrap();
        assert!(
            decide(false, Some(&path), &mut "y\n".as_bytes(), &mut output)
                .unwrap()
                .is_none()
        );
        assert!(output.is_empty());
    }

    #[test]
    fn do_not_track_and_a_missing_answer_share_nothing() {
        let directory = TestDirectory::new();
        let path = directory.0.join(CHOICE_FILE);
        let mut output = Vec::new();

        save_choice(&path, true).unwrap();
        assert!(
            decide(true, Some(&path), &mut "y\n".as_bytes(), &mut output)
                .unwrap()
                .is_none()
        );
        assert!(output.is_empty(), "DO_NOT_TRACK skips the question");

        fs::remove_file(&path).unwrap();
        assert!(
            decide(false, Some(&path), &mut "".as_bytes(), &mut output)
                .unwrap()
                .is_none()
        );
        assert!(load_choice(&path).unwrap().is_none(), "ask again next time");

        output.clear();
        assert!(
            decide(false, None, &mut "y\n".as_bytes(), &mut output)
                .unwrap()
                .is_none()
        );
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
    fn separate_games_can_queue_and_acknowledge_runs_without_losing_each_others() {
        let directory = TestDirectory::new();
        let profile = directory.0.join("online/bird.json");
        let consent = test_consent(&directory.0);
        let first = RunQueue::new(&profile, consent.clone(), "https://example.test");
        let second = RunQueue::new(&profile, consent.clone(), "https://example.test");
        let a = sample_run(&"a".repeat(32));
        let b = sample_run(&"b".repeat(32));

        first.push(&a).unwrap();
        let (path, sending) = first.next().unwrap().unwrap();
        assert_eq!(sending, a);
        second.push(&b).unwrap();
        first.remove(&path).unwrap();

        let (path, reloaded) = RunQueue::new(&profile, consent, "https://example.test")
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(reloaded, b);
        second.remove(&path).unwrap();
        assert!(first.next().unwrap().is_none());
    }

    #[test]
    fn opting_out_revokes_a_live_queue_even_after_opting_in_again() {
        let directory = TestDirectory::new();
        let profile = directory.0.join("online/bird.json");
        let consent = test_consent(&directory.0);
        let first = RunQueue::new(&profile, consent.clone(), "https://example.test");
        let a = sample_run(&"a".repeat(32));
        first.push(&a).unwrap();
        let (old_path, _) = first.next().unwrap().unwrap();

        save_choice(&consent.path, false).unwrap();
        assert_eq!(delete_queued_runs(&consent.path).unwrap(), 1);
        let next_consent = test_consent(&directory.0);
        assert!(!consent.is_current());
        assert!(next_consent.is_current());
        first.push(&a).unwrap();
        first.remove(&old_path).unwrap();
        assert!(!first.directory.exists());
        assert!(
            RunQueue::new(&profile, next_consent, "https://example.test")
                .next()
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn old_runs_wait_for_the_leaderboard_the_player_used() {
        let directory = TestDirectory::new();
        let consent = test_consent(&directory.0);
        let profile = directory.0.join("bird.json");
        let original = RunQueue::new(&profile, consent.clone(), "https://original.test");
        let other = RunQueue::new(&profile, consent, "https://other.test");
        let a = sample_run(&"a".repeat(32));
        let b = sample_run(&"b".repeat(32));

        original.push(&a).unwrap();
        assert!(other.next().unwrap().is_none());
        other.push(&b).unwrap();
        assert_eq!(other.next().unwrap().unwrap().1, b);
        assert_eq!(original.next().unwrap().unwrap().1, a);
    }

    #[test]
    fn the_queue_is_bounded_and_a_damaged_run_does_not_block_the_rest() {
        let directory = TestDirectory::new();
        let consent = test_consent(&directory.0);
        let queue = RunQueue::new(
            &directory.0.join("bird.json"),
            consent,
            "https://example.test",
        );
        for index in 0..(MAX_QUEUED_RUNS + 2) {
            queue.push(&sample_run(&format!("{index:032x}"))).unwrap();
        }
        assert_eq!(queue.paths().unwrap().len(), MAX_QUEUED_RUNS);
        let (path, run) = queue.next().unwrap().unwrap();
        assert_eq!(run.id, format!("{:032x}", 2));

        fs::write(&path, b"{").unwrap();
        assert_eq!(queue.next().unwrap().unwrap().1.id, format!("{:032x}", 3));
        assert!(!path.exists());
    }
}
