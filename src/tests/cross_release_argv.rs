//! Pinned cross-release argv. A worker spawned, a command typed into a pane or a hook
//! persisted in a provider's settings by one release is parsed by the next release's binary
//! (a running pane keeps the old text; a settings file keeps the old hook). Each case below is
//! the exact argv a writer produces today (`background::self_worker`, the pane `format!`s,
//! `hooks::command`, `launch_settings`), parsed by today's `Cli`, with its meaning asserted.
//! Renaming a subcommand, turning a positional into a flag or the other way round fails here.
use super::super::*;

const EXE: &str = "/opt/sessionsation/bin/sessionsation";
const ROOT: &str = "/srv/state";
const ID: &str = "0f0f0f0f-0000-4000-8000-000000000001";
const GEN: &str = "g-0123456789abcdef";

/// `main` parses on the process main thread (8 MiB); the derived parser of this many
/// subcommands overflows a test thread's default stack in debug builds.
fn on_large_stack(test: fn()) {
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(test)
        .unwrap()
        .join()
        .unwrap();
}
fn parse(argv: &[&str]) -> Cli {
    Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{argv:?} no longer parses: {e}"))
}
/// `self_worker(paths, log, args)`: `<exe> --data-dir <root> <args…>`.
fn worker(args: &[&str]) -> Cli {
    let mut argv = vec![EXE, "--data-dir", ROOT];
    argv.extend_from_slice(args);
    let cli = parse(&argv);
    assert_eq!(cli.data_dir.as_deref(), Some(std::path::Path::new(ROOT)));
    assert!(cli.permissions.is_none());
    cli
}

#[test]
fn every_hidden_worker_takes_its_id_as_one_positional() {
    on_large_stack(every_hidden_worker_takes_its_id_as_one_positional_body);
}
fn every_hidden_worker_takes_its_id_as_one_positional_body() {
    // (subcommand, the id it was given) for every id-taking hidden worker.
    type IdOf = fn(Commands) -> Option<String>;
    let cases: [(&str, IdOf); 20] = [
        ("account-delete-worker", |c| match c {
            Commands::AccountDeleteWorker { request_id } => Some(request_id),
            _ => None,
        }),
        ("conversation-worker", |c| match c {
            Commands::ConversationWorker { request_id } => Some(request_id),
            _ => None,
        }),
        ("claude-switch-worker", |c| match c {
            Commands::ClaudeSwitchWorker { request_id } => Some(request_id),
            _ => None,
        }),
        ("root-rekey-worker", |c| match c {
            Commands::RootRekeyWorker { session_id } => Some(session_id),
            _ => None,
        }),
        ("launch-worker", |c| match c {
            Commands::LaunchWorker { request_id } => Some(request_id),
            _ => None,
        }),
        ("launch-run", |c| match c {
            Commands::LaunchRun { request_id } => Some(request_id),
            _ => None,
        }),
        ("resume-worker", |c| match c {
            Commands::ResumeWorker { request_id } => Some(request_id),
            _ => None,
        }),
        ("space-move-worker", |c| match c {
            Commands::SpaceMoveWorker { request_id } => Some(request_id),
            _ => None,
        }),
        ("resume-run", |c| match c {
            Commands::ResumeRun { request_id } => Some(request_id),
            _ => None,
        }),
        ("message-recovery-worker", |c| match c {
            Commands::MessageRecoveryWorker { message_id } => Some(message_id),
            _ => None,
        }),
        ("message-recovery-run", |c| match c {
            Commands::MessageRecoveryRun { message_id } => Some(message_id),
            _ => None,
        }),
        ("claude-delivery-worker", |c| match c {
            Commands::ClaudeDeliveryWorker { message_id } => Some(message_id),
            _ => None,
        }),
        ("claude-host-worker", |c| match c {
            Commands::ClaudeHostWorker { conversation_id } => Some(conversation_id),
            _ => None,
        }),
        ("claude-peer-worker", |c| match c {
            Commands::ClaudePeerWorker { message_id } => Some(message_id),
            _ => None,
        }),
        ("claude-idle-worker", |c| match c {
            Commands::ClaudeIdleWorker { id } => Some(id),
            _ => None,
        }),
        ("claude-terminal-worker", |c| match c {
            Commands::ClaudeTerminalWorker { message_id } => Some(message_id),
            _ => None,
        }),
        ("gemini-terminal-worker", |c| match c {
            Commands::GeminiTerminalWorker { message_id } => Some(message_id),
            _ => None,
        }),
        ("antigravity-terminal-worker", |c| match c {
            Commands::AntigravityTerminalWorker { message_id } => Some(message_id),
            _ => None,
        }),
        ("model-change-worker", |c| match c {
            Commands::ModelChangeWorker { id } => Some(id),
            _ => None,
        }),
        ("handoff-worker", |c| match c {
            Commands::HandoffWorker { job } => Some(job),
            _ => None,
        }),
    ];
    for (name, id_of) in cases {
        // `handoff-worker` is the one worker whose id is a flag (`--job`).
        let argv: Vec<&str> = if name == "handoff-worker" {
            vec![name, "--job", ID]
        } else {
            vec![name, ID]
        };
        let cli = worker(&argv);
        assert_eq!(id_of(cli.command).as_deref(), Some(ID), "{name}");
        // The id is exactly one positional: a second one, or the id as a flag, is refused.
        let mut extra = argv.clone();
        extra.push("extra");
        assert!(
            Cli::try_parse_from([EXE, "--data-dir", ROOT].into_iter().chain(extra)).is_err(),
            "{name} accepts a second positional"
        );
    }
    // `handoff-worker` refuses a positional job id; the others refuse a missing id.
    assert!(Cli::try_parse_from([EXE, "--data-dir", ROOT, "handoff-worker", ID]).is_err());
    for name in [
        "launch-run",
        "resume-run",
        "root-rekey-worker",
        "launch-worker",
        "resume-worker",
        "claude-switch-worker",
        "message-recovery-worker",
        "claude-delivery-worker",
    ] {
        assert!(
            Cli::try_parse_from([EXE, "--data-dir", ROOT, name]).is_err(),
            "{name} without an id"
        );
    }
}

#[test]
fn id_less_hidden_workers_take_no_arguments() {
    on_large_stack(id_less_hidden_workers_take_no_arguments_body);
}
fn id_less_hidden_workers_take_no_arguments_body() {
    assert!(matches!(
        worker(&["auto-recover-tick"]).command,
        Commands::AutoRecoverTick
    ));
    assert!(matches!(
        worker(&["snapshot-refresh"]).command,
        Commands::SnapshotRefresh
    ));
    assert!(Cli::try_parse_from([EXE, "--data-dir", ROOT, "snapshot-refresh", ID]).is_err());
}

/// `launch.rs` types `cd -- <dir> && SESSIONSATION_HERDR_SESSION=<s>
/// SESSIONSATION_LAUNCHER_BYPASS=1 <exe> --data-dir <root> launch-run <id>` into a pane;
/// `resume.rs` the same with `resume-run`; `recovery/launching.rs` with
/// `message-recovery-run`. After the shell: these argv.
#[test]
fn pane_typed_runs_parse_as_written() {
    on_large_stack(pane_typed_runs_parse_as_written_body);
}
fn pane_typed_runs_parse_as_written_body() {
    let Commands::LaunchRun { request_id } = worker(&["launch-run", ID]).command else {
        panic!("launch-run");
    };
    assert_eq!(request_id, ID);
    let Commands::ResumeRun { request_id } = worker(&["resume-run", ID]).command else {
        panic!("resume-run");
    };
    assert_eq!(request_id, ID);
    let Commands::MessageRecoveryRun { message_id } = worker(&["message-recovery-run", ID]).command
    else {
        panic!("message-recovery-run");
    };
    assert_eq!(message_id, ID);
}

/// `provider/claude/attach.rs` types `cd -- <dir> && exec env -u TMUX -u TMUX_PANE
/// SESSIONSATION_HERDR_SESSION=<s> <exe> --data-dir <root> claude-attach <session>
/// --expected-generation <gen>`.
#[test]
fn claude_attach_takes_a_positional_session_and_an_expected_generation_flag() {
    on_large_stack(claude_attach_takes_a_positional_session_and_an_expected_generation_flag_body);
}
fn claude_attach_takes_a_positional_session_and_an_expected_generation_flag_body() {
    let Commands::ClaudeAttach {
        session,
        expected_generation,
    } = worker(&["claude-attach", ID, "--expected-generation", GEN]).command
    else {
        panic!("claude-attach");
    };
    assert_eq!((session.as_str(), expected_generation.as_str()), (ID, GEN));
    // The flag is required and is not positional.
    assert!(Cli::try_parse_from([EXE, "--data-dir", ROOT, "claude-attach", ID]).is_err());
    assert!(Cli::try_parse_from([EXE, "--data-dir", ROOT, "claude-attach", ID, GEN]).is_err());
}

/// The resume a pane is given after a switch (`claude_switch.rs`), an auto-recover
/// (`auto_recover.rs`), a hosting move (`external/hosting.rs`), a root re-key
/// (`root_migrate/session.rs`, with `--confirm-unfinished`) and the launcher's `exec`
/// argv (`api.rs`): `<exe> --data-dir <root> [--permissions yolo|default] resume <session>
/// --expected-generation <gen> [--confirm-unfinished]`.
#[test]
fn resume_with_expected_generation_parses_in_every_written_form() {
    on_large_stack(resume_with_expected_generation_parses_in_every_written_form_body);
}
fn resume_with_expected_generation_parses_in_every_written_form_body() {
    let resume = |cli: Cli| match cli.command {
        Commands::Resume {
            session,
            expected_generation,
            confirm_unfinished,
            name,
        } => (session, expected_generation, confirm_unfinished, name),
        _ => panic!("not a resume"),
    };
    let plain = parse(&[
        EXE,
        "--data-dir",
        ROOT,
        "resume",
        ID,
        "--expected-generation",
        GEN,
    ]);
    assert!(plain.permissions.is_none());
    assert_eq!(resume(plain), (ID.into(), GEN.into(), false, None));
    for (mode, want) in [
        ("yolo", config::LaunchPermissions::Yolo),
        ("default", config::LaunchPermissions::Default),
    ] {
        let cli = parse(&[
            EXE,
            "--data-dir",
            ROOT,
            "--permissions",
            mode,
            "resume",
            ID,
            "--expected-generation",
            GEN,
        ]);
        assert_eq!(cli.permissions, Some(want));
        assert_eq!(cli.data_dir.as_deref(), Some(std::path::Path::new(ROOT)));
        assert_eq!(resume(cli), (ID.into(), GEN.into(), false, None));
    }
    let rekey = parse(&[
        EXE,
        "--data-dir",
        ROOT,
        "--permissions",
        "yolo",
        "resume",
        ID,
        "--expected-generation",
        GEN,
        "--confirm-unfinished",
    ]);
    assert_eq!(resume(rekey), (ID.into(), GEN.into(), true, None));
    // The launcher's exec argv (no --data-dir: the client's own default root).
    assert_eq!(
        resume(parse(&[EXE, "resume", ID, "--expected-generation", GEN])),
        (ID.into(), GEN.into(), false, None)
    );
    // --expected-generation is required.
    assert!(Cli::try_parse_from([EXE, "--data-dir", ROOT, "resume", ID]).is_err());
}

/// Both persisted `provider-hook` forms: the statusline command `launch_settings` writes
/// (`'<exe>' provider-hook claude-statusline`) and the hook entry `hooks::command` writes
/// (`'<exe>' provider-hook claude-event 2>/dev/null || true`); after the shell: the argv below.
#[test]
fn persisted_provider_hook_forms_parse() {
    on_large_stack(persisted_provider_hook_forms_parse_body);
}
fn persisted_provider_hook_forms_parse_body() {
    let statusline = sessionsation::provider::claude::launch_settings(
        std::path::Path::new(EXE),
        config::LaunchPermissions::Default,
        0,
    );
    let statusline: Value = serde_json::from_str(&statusline).unwrap();
    assert_eq!(
        statusline["statusLine"]["command"],
        format!("'{EXE}' provider-hook claude-statusline")
    );
    assert_eq!(
        sessionsation::provider::claude::hooks::command(std::path::Path::new(EXE)),
        format!("'{EXE}' provider-hook claude-event 2>/dev/null || true")
    );
    let hook = |argv: &[&str]| match parse(argv).command {
        Commands::ProviderHook { command } => command,
        _ => panic!("{argv:?} is not a provider hook"),
    };
    assert!(matches!(
        hook(&[EXE, "provider-hook", "claude-statusline"]),
        ProviderHookCommand::ClaudeStatusline { record_only: false }
    ));
    assert!(matches!(
        hook(&[EXE, "provider-hook", "claude-statusline", "--record-only"]),
        ProviderHookCommand::ClaudeStatusline { record_only: true }
    ));
    assert!(matches!(
        hook(&[EXE, "provider-hook", "claude-event"]),
        ProviderHookCommand::ClaudeEvent
    ));
    // The markers that recognise an installed hook are the argv words themselves.
    assert_eq!(
        sessionsation::provider::claude::hooks::MARKER,
        "provider-hook claude-event"
    );
}

/// Every hidden subcommand ending in `-worker` or `-run`, plus the id-less internal ones, with
/// its arguments: `(subcommand, [(argument id, long flag or positional)])`. A new worker is
/// added here deliberately; a renamed or reshaped one fails.
#[test]
fn hidden_worker_argument_names_are_pinned() {
    on_large_stack(hidden_worker_argument_names_are_pinned_body);
}
fn hidden_worker_argument_names_are_pinned_body() {
    use clap::CommandFactory;
    type Args = Vec<(String, Option<String>)>;
    let command = Cli::command();
    let actual: Vec<(String, Args)> = command
        .get_subcommands()
        .filter(|c| c.is_hide_set())
        .filter(|c| {
            let n = c.get_name();
            n.ends_with("-worker")
                || n.ends_with("-run")
                || matches!(
                    n,
                    "claude-attach" | "auto-recover-tick" | "snapshot-refresh" | "provider-hook"
                )
        })
        .map(|c| {
            let args = c
                .get_arguments()
                .filter(|a| !a.is_global_set() && a.get_id() != "help")
                .map(|a| (a.get_id().to_string(), a.get_long().map(str::to_owned)))
                .collect();
            (c.get_name().to_owned(), args)
        })
        .collect();
    let positional = |id: &str| (id.to_owned(), None);
    let want: Vec<(String, Args)> = vec![
        ("account-delete-worker", vec![positional("request_id")]),
        ("conversation-worker", vec![positional("request_id")]),
        ("claude-switch-worker", vec![positional("request_id")]),
        ("root-rekey-worker", vec![positional("session_id")]),
        ("auto-recover-tick", vec![]),
        ("snapshot-refresh", vec![]),
        ("launch-worker", vec![positional("request_id")]),
        ("launch-run", vec![positional("request_id")]),
        ("resume-worker", vec![positional("request_id")]),
        ("space-move-worker", vec![positional("request_id")]),
        ("resume-run", vec![positional("request_id")]),
        (
            "claude-attach",
            vec![
                positional("session"),
                (
                    "expected_generation".into(),
                    Some("expected-generation".into()),
                ),
            ],
        ),
        ("message-recovery-worker", vec![positional("message_id")]),
        ("message-recovery-run", vec![positional("message_id")]),
        ("claude-delivery-worker", vec![positional("message_id")]),
        ("claude-host-worker", vec![positional("conversation_id")]),
        ("claude-peer-worker", vec![positional("message_id")]),
        ("claude-idle-worker", vec![positional("id")]),
        ("claude-terminal-worker", vec![positional("message_id")]),
        ("gemini-terminal-worker", vec![positional("message_id")]),
        (
            "antigravity-terminal-worker",
            vec![positional("message_id")],
        ),
        ("model-change-worker", vec![positional("id")]),
        ("provider-hook", vec![]),
        ("handoff-worker", vec![("job".into(), Some("job".into()))]),
    ]
    .into_iter()
    .map(|(n, a)| (n.to_owned(), a))
    .collect();
    assert_eq!(actual, want);
    let hook: Vec<(String, Vec<String>)> = command
        .find_subcommand("provider-hook")
        .unwrap()
        .get_subcommands()
        .map(|c| {
            let args = c
                .get_arguments()
                .filter(|a| a.get_id() != "help")
                .map(|a| format!("{}={:?}", a.get_id(), a.get_long()))
                .collect();
            (c.get_name().to_owned(), args)
        })
        .collect();
    assert_eq!(
        hook,
        [
            (
                "claude-statusline".to_owned(),
                vec![r#"record_only=Some("record-only")"#.to_owned()]
            ),
            ("claude-event".to_owned(), vec![])
        ]
    );
}
