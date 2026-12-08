use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

fn dbird(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dbird"))
        .args(args)
        .stdin(Stdio::null())
        .env_remove("NO_COLOR")
        .env("TERM", "xterm-256color")
        .env("CLICOLOR_FORCE", "1")
        .output()
        .unwrap()
}

#[test]
fn a_bare_run_without_a_terminal_prints_help_and_succeeds() {
    let output = dbird(&[]);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("Controls:"));
    assert!(help.ends_with("dbird needs an interactive terminal to play.\n"));
    assert!(!help.contains('\x1b'));
}

#[test]
fn explicit_game_options_still_require_a_terminal() {
    for args in [
        &["--mute"][..],
        &["--seed=5"],
        &["--no-color"],
        &["--online=PlayerOne"],
    ] {
        let output = dbird(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("terminal")
        );
    }
}

#[test]
fn help_accepts_no_color_in_every_position_and_pipes_stay_plain() {
    let root = dbird(&["--help"]);
    let update = dbird(&["update", "--help"]);
    for (expected, forms) in [
        (
            &root.stdout,
            vec![
                vec!["-h"],
                vec!["help"],
                vec!["--no-color", "help"],
                vec!["help", "--no-color"],
            ],
        ),
        (
            &update.stdout,
            vec![
                vec!["help", "update"],
                vec!["help", "update", "--no-color"],
                vec!["help", "--no-color", "update"],
                vec!["--no-color", "help", "update"],
                vec!["--no-color", "update", "-h"],
                vec!["update", "--no-color", "-h"],
            ],
        ),
    ] {
        assert!(!expected.contains(&0x1b));
        for args in forms {
            let output = dbird(&args);
            assert!(output.status.success(), "{args:?}: {output:?}");
            assert!(output.stderr.is_empty());
            assert_eq!(&output.stdout, expected, "{args:?}");
        }
    }
}

#[test]
fn online_name_mistakes_are_reported_before_terminal_or_profile_access() {
    for name in [
        "",
        "ab",
        "bird name",
        "_bird",
        "bïrd",
        "way-too-long-for-dbird",
    ] {
        let output = dbird(&["--online", name]);
        assert_eq!(output.status.code(), Some(2), "{name:?}: {output:?}");
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("--online"));
        assert!(error.contains("--help"));
        assert!(!error.contains('\x1b'));
    }
}

#[test]
fn all_version_forms_print_the_name_and_version() {
    for args in [
        &["-V"][..],
        &["--version"],
        &["version"],
        &["--no-color", "version"],
        &["version", "--no-color"],
    ] {
        let output = dbird(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty());
        assert_eq!(
            output.stdout,
            format!("dbird {}\n", env!("CARGO_PKG_VERSION")).as_bytes()
        );
    }
}

static STATE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A private dbird state directory for one test, removed afterwards.
struct StateHome(PathBuf);

impl StateHome {
    fn new() -> Self {
        let sequence = STATE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("dbird-cli-state-{}-{sequence}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn dbird_directory(&self) -> PathBuf {
        self.0.join("dbird")
    }

    fn run(&self, args: &[&str], do_not_track: Option<&str>) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dbird"));
        command
            .args(args)
            .stdin(Stdio::null())
            .env("XDG_STATE_HOME", &self.0)
            .env_remove("DO_NOT_TRACK")
            .env_remove("NO_COLOR");
        if let Some(value) = do_not_track {
            command.env("DO_NOT_TRACK", value);
        }
        command.output().unwrap()
    }

    fn says(&self, args: &[&str], do_not_track: Option<&str>) -> String {
        let output = self.run(args, do_not_track);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for StateHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn telemetry_can_be_shown_turned_on_and_turned_off() {
    let state = StateHome::new();
    const ON: &str = "Telemetry is on: online games share gameplay telemetry.\n";

    assert_eq!(
        state.says(&["telemetry"], None),
        "Telemetry hasn't been chosen yet: the next online game asks first.\n"
    );
    assert_eq!(state.says(&["telemetry", "on"], None), ON);
    assert_eq!(
        fs::read_to_string(state.dbird_directory().join("telemetry.json")).unwrap(),
        "{\"version\":1,\"share\":true}\n"
    );
    assert_eq!(state.says(&["telemetry"], None), ON);
    assert_eq!(state.says(&["telemetry"], Some("0")), ON);
    assert_eq!(
        state.says(&["telemetry"], Some("1")),
        format!("{ON}DO_NOT_TRACK is set, so nothing is shared while it is.\n")
    );

    // Two runs are still waiting to be sent for one player.
    let online = state.dbird_directory().join("online");
    fs::create_dir_all(&online).unwrap();
    let run = |id: &str| {
        format!(
            r#"{{"id":"{id}","session_id":"s","started_at":0,"duration_ms":0,"score":0,"ending":"died","flaps":[],"version":"1","os":"linux"}}"#
        )
    };
    fs::write(
        online.join("bird.runs.json"),
        format!(r#"{{"version":1,"runs":[{},{}]}}"#, run("a"), run("b")),
    )
    .unwrap();
    fs::write(online.join("bird.json"), "the profile stays").unwrap();

    assert_eq!(
        state.says(&["telemetry", "off"], None),
        "Telemetry is off: nothing is shared, and 2 unsent runs were deleted.\n"
    );
    assert!(!online.join("bird.runs.json").exists());
    assert_eq!(
        fs::read_to_string(online.join("bird.json")).unwrap(),
        "the profile stays"
    );
    assert_eq!(
        state.says(&["telemetry"], None),
        "Telemetry is off: nothing is shared.\n"
    );
}

#[test]
fn a_damaged_telemetry_choice_is_an_error_until_it_is_set_again() {
    let state = StateHome::new();
    fs::create_dir_all(state.dbird_directory()).unwrap();
    fs::write(state.dbird_directory().join("telemetry.json"), "not json").unwrap();

    let output = state.run(&["telemetry"], None);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.starts_with("dbird: telemetry choice"), "{error}");
    assert!(error.contains("dbird telemetry off"), "{error}");

    state.says(&["telemetry", "off"], None);
    assert_eq!(
        state.says(&["telemetry"], None),
        "Telemetry is off: nothing is shared.\n"
    );
}
