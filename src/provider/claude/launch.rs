//! Claude new/resume launches in the current terminal. The catalog entry (with
//! the native session id chosen here) is recorded before Claude is exec'd in
//! place, so the recorded PID/start time is the Claude process itself.
use super::{Enrolled, Observation};
use crate::{
    catalog,
    config::{Config, LaunchPermissions},
    paths::Paths,
    provider::{ProviderId, claude},
};
use anyhow::{Context, Result, bail, ensure};
use std::{os::unix::process::CommandExt, path::Path};

fn context(paths: &Paths, name: &str) -> Result<(Enrolled, Config)> {
    // Contract 1.77.0: a tagged account is never read by root; its home is the sandbox's.
    if let Some(a) = crate::provider::resolve::confined_account(paths, ProviderId::Claude, name)? {
        ensure!(a.enabled, "ACCOUNT_UNAVAILABLE: account is disabled");
        let enrolled = Enrolled {
            name: a.name,
            home: std::path::PathBuf::new(),
            enabled: a.enabled,
            auth_required: a.auth_required,
        };
        return Ok((enrolled, crate::store::load_config(paths)?));
    }
    let account = claude::account(paths, name)?;
    crate::accounts::ensure_available(paths, ProviderId::Claude, name)?;
    ensure!(account.enabled, "ACCOUNT_UNAVAILABLE: account is disabled");
    ensure!(
        account.home.is_dir(),
        "ACCOUNT_HOME_UNAVAILABLE: the Claude config home does not exist"
    );
    // Create or repair the shared-store links before any Claude process uses the home.
    crate::shared_state::ensure_links(paths, &account.home)?;
    Ok((account, crate::store::load_config(paths)?))
}

/// Resume preconditions shared by the CLI, launcher and HERDR resume paths.
pub fn ensure_resumable(session: &catalog::Session, observation: &Observation) -> Result<()> {
    ensure!(
        session.provider == ProviderId::Claude.as_str(),
        "UNSUPPORTED_PROVIDER_OPERATION"
    );
    match observation.availability {
        "running" => bail!("SESSION_ALREADY_RUNNING: already running; focus it"),
        "stale" => bail!(
            "SESSION_STALE: the Claude transcript for this session is missing from its account config home"
        ),
        "stopped" => {}
        _ => bail!("SESSION_STATE_UNVERIFIED: the Claude session state could not be observed"),
    }
    // A recorded terminal blocks resume only while its exact process may still
    // hold this conversation: gone (killed, PID reused) or verifiably switched to
    // another conversation in the same terminal no longer does.
    ensure!(
        observation.attachment_switched
            || session.attachment.as_ref().is_none_or(|a| {
                crate::external::attachment_definitely_gone(a.pid, a.process_start)
            }),
        "SESSION_ALREADY_RUNNING: already running; focus it"
    );
    Ok(())
}
/// Contract 1.66.2: a session with no transcript (stopped before its first turn) may be
/// started again under its conversation id: nothing holds it and its recorded process is gone.
pub fn ensure_fresh_start(session: &catalog::Session, observation: &Observation) -> Result<()> {
    ensure!(
        session.provider == ProviderId::Claude.as_str(),
        "UNSUPPORTED_PROVIDER_OPERATION"
    );
    ensure!(
        observation.availability == "stale" && observation.transcript.is_none(),
        "SESSION_STATE_UNVERIFIED: the Claude session has history or a process; it is resumed, not started again"
    );
    ensure!(
        session.attachment.as_ref().is_none_or(|a| {
            crate::external::attachment_definitely_gone(a.pid, a.process_start)
        }),
        "SESSION_ALREADY_RUNNING: already running; focus it"
    );
    Ok(())
}
/// The directory a stopped session resumes in: catalog record, then transcript.
pub fn resume_directory(session: &catalog::Session, observation: &Observation) -> Result<String> {
    let directory = session
        .directory
        .clone()
        .or_else(|| observation.directory.clone())
        .context("SAVED_DIRECTORY_UNAVAILABLE")?;
    ensure!(
        Path::new(&directory).is_absolute() && Path::new(&directory).is_dir(),
        "SAVED_DIRECTORY_UNAVAILABLE"
    );
    Ok(directory)
}

/// Launch settings; an untagged home also accepts inbound peer messages (never a tagged one).
fn settings_for(config: &Config, mode: LaunchPermissions, home: Option<&Path>) -> Result<String> {
    let exe = crate::provider::claude::hooks::executable()?;
    let settings = claude::launch_settings(&exe, mode, config.claude_statusline_refresh_seconds);
    Ok(home.map_or_else(
        || settings.clone(),
        |h| claude::native_peer::with_inbound_accept(&settings, h),
    ))
}
fn exec(p: &Paths, home: &Path, cwd: &Path, argv: &[String], s: &catalog::Session) -> Result<()> {
    let config = &crate::store::load_config(p)?;
    let mut command = claude::command(config, home);
    // Contract 1.62.0 (SM7).
    crate::provider::set_session_env(&mut command, &s.id);
    if home.as_os_str().is_empty() {
        // Tagged (1.77.0): launch-prep does hooks and trust as the agent inside the sandbox.
        let account = crate::provider::resolve::confined_of(p, s)?.context("ACCOUNT_NOT_FOUND")?;
        let writable = crate::agent::session_writable(p, s, cwd)?;
        command.args(&argv[1..]).current_dir(cwd);
        let plan = crate::agent::sandbox::session_plan(p, s, &account, &command, &writable)?;
        crate::external::reap::enter(p, &s.id, None, true)?; // 1.78.0: bwrap and all inside
        match crate::agent::sandbox::enter(&plan)? {}
    }
    command.envs(crate::provider::session_tmp_of(p, s)?);
    if argv.iter().any(|a| a == claude::YOLO_FLAG) {
        claude::allow_bypass(&mut command);
        if config.claude_pretrust_folders {
            claude::trust::pretrust_before_start(home, cwd);
        }
    }
    command.args(&argv[1..]).current_dir(cwd);
    crate::external::reap::enter(p, &s.id, None, false)?;
    Err(command.exec()).context("could not launch Claude")
}

/// Start a new Claude session in this terminal. `creation` is an admitted API
/// launch (request id, reserved name) completed instead of a fresh catalog entry.
pub async fn exec_new(
    paths: &Paths,
    account: &str,
    label: Option<&str>,
    creation: Option<&str>,
) -> Result<()> {
    let (account, config) = context(paths, account)?;
    let cwd = std::env::current_dir()?;
    ensure!(cwd.is_dir(), "working directory is not a directory");
    let directory = cwd.to_str().context("working directory is not UTF-8")?;
    let tagged = account.home.as_os_str().is_empty();
    if !tagged {
        claude::prelaunch_gate(&config, &account.home).await?;
    }
    let id = uuid::Uuid::new_v4().to_string();
    let attachment = crate::external::current_attachment(paths)?;
    let session = match creation {
        Some(request) => crate::launch::attached(paths, request, &id, attachment)?,
        None => catalog::record_provider_launch(
            paths,
            ProviderId::Claude,
            &account.name,
            &id,
            label
                .or_else(|| cwd.file_name().and_then(|n| n.to_str()))
                .unwrap_or("claude"),
            Some(directory),
            attachment,
        )?,
    };
    let mode = config.effective_launch_permissions();
    let settings = settings_for(&config, mode, (!tagged).then_some(account.home.as_path()))?;
    // Contract 1.49.0: an admitted launch carries its exact model and effort; a one-pass
    // `session launch` that asked for initial-prompt delivery hands the brief over here.
    let mut options = claude::StartOptions::default();
    if let Some(request) = creation
        && let Ok(receipt) = crate::launch::status(paths, request)
    {
        options.model = receipt.request.model.clone();
        options.effort = receipt.request.reasoning_effort.clone();
        // Never fails the start: an unreadable brief stays undelivered and the one-pass
        // record ends `ready_timeout` instead.
        options.prompt = crate::session_launch::initial_prompt(paths, request)
            .ok()
            .flatten();
    }
    let argv = claude::new_argv_with(&config, &id, &session.name, &settings, mode, &options);
    exec(paths, &account.home, &cwd, &argv, &session)
}

/// Resume a stopped Claude session in its recorded directory, in this terminal.
pub async fn exec_resume(paths: &Paths, id: &str, generation: &str) -> Result<()> {
    let session = catalog::resolve(paths, id, generation)?;
    ensure!(
        session.provider == ProviderId::Claude.as_str(),
        "UNSUPPORTED_PROVIDER_OPERATION"
    );
    let (account, config) = context(paths, &session.account)?;
    crate::lifecycle::ensure_available(paths, &session.conversation_id, None)?;
    let _lock = crate::external::conversation_lock(paths, &session.conversation_id)?;
    crate::messaging::headless::ensure_idle(paths, &session.conversation_id)?;
    let tagged = account.home.as_os_str().is_empty();
    let mut observation = claude::observe(
        &account.home,
        &session.conversation_id,
        session.attachment.as_ref(),
    );
    if tagged {
        // Contract 1.77.0: the transcript is looked up as the agent, in the session's home.
        let found = crate::agent::session_transcript(paths, &session)?.and_then(|(_, t)| t);
        observation.availability = if found.is_some() { "stopped" } else { "stale" };
        observation.transcript = found.map(Into::into);
    }
    // Contract 1.66.2: only the `api resume-launch` that typed this command, and that
    // admitted the session as having no history, starts it again under the same id.
    let fresh = crate::inline::fresh_start_owned(paths, &session.id);
    if fresh {
        ensure_fresh_start(&session, &observation)?;
    } else {
        ensure_resumable(&session, &observation)?;
    }
    let directory = resume_directory(&session, &observation)?;
    if !tagged {
        claude::prelaunch_gate(&config, &account.home).await?;
    }
    let attachment = crate::external::current_attachment(paths)?;
    let current = catalog::move_attachment(paths, &session, attachment, None)?;
    crate::inline::mark_attached(paths);
    let mode = config.effective_launch_permissions();
    let settings = settings_for(&config, mode, (!tagged).then_some(account.home.as_path()))?;
    let mut argv = if fresh {
        claude::new_argv_with(
            &config,
            &current.conversation_id,
            &current.name,
            &settings,
            mode,
            &claude::StartOptions::default(),
        )
    } else {
        claude::resume_argv(
            &config,
            &current.conversation_id,
            &current.name,
            &settings,
            mode,
        )
    };
    // Contract 1.49.0: the last recorded model and effort, never the account default.
    argv.extend(claude::resume_model_args(
        crate::session_model::current(paths, &current.conversation_id, Some(&account.home))
            .as_ref(),
    ));
    exec(paths, &account.home, Path::new(&directory), &argv, &current)
}
