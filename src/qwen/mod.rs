mod config;
pub(crate) mod events;
mod http;
pub(crate) mod windows;

use self::{
    config::{AGENT, CLIENT_MODEL, Config, Limits, MODEL},
    events::{Message, Output, read_pipe},
    http::{Engine, Proxy, millis},
    windows::{Job, Sample, SingleRun, adapter_sample},
};
use agentcore_team::{Attempt, Board, TaskDetails};
use clap::Subcommand;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Print the adapter-managed workspace directory for a project.
    Workspace { project: i64 },
    /// Claim one confirmed task and run it using standalone OpenCode.
    Run {
        task: i64,
        #[arg(long)]
        config: PathBuf,
        /// Reuse a successful session of a related task with the same project and profile.
        #[arg(long)]
        resume_task: Option<i64>,
    },
    /// Ask the supervisor to stop this attempt and drain the local model connection.
    Cancel {
        task: i64,
        #[arg(long)]
        attempt: i64,
    },
}

pub(crate) fn require_local(path: &Path) -> Result<()> {
    let absolute = std::path::absolute(path)?;
    let mut existing = absolute.as_path();
    while !existing.exists() {
        existing = existing.parent().ok_or("cannot resolve local path")?;
    }
    let resolved = existing.canonicalize()?;
    for candidate in [&absolute, &resolved] {
        let under_sync_root = ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"]
            .into_iter()
            .filter_map(env::var_os)
            .any(|one| {
                candidate
                    .to_string_lossy()
                    .to_lowercase()
                    .starts_with(&one.to_string_lossy().to_lowercase())
            });
        if under_sync_root
            || candidate.components().any(|part| {
                part.as_os_str()
                    .to_string_lossy()
                    .to_lowercase()
                    .starts_with("onedrive")
            })
        {
            return Err("Qwen runtime and its work database must be outside OneDrive".into());
        }
    }
    Ok(())
}

pub(crate) fn command(board: &mut Board, action: Action, local_root: &Path) -> Result<()> {
    require_local(local_root)?;
    match action {
        Action::Workspace { project } => {
            if !board.projects()?.iter().any(|item| item.id == project) {
                return Err("project not found".into());
            }
            let work = workspace(board, local_root, project)?;
            print(&json!({"workspace":work}))?;
        }
        Action::Run {
            task,
            config,
            resume_task,
        } => run(board, local_root, task, &config, resume_task)?,
        Action::Cancel { task, attempt } => {
            board.qwen_cancel(task, attempt)?;
            print(&json!({"task":task,"attempt":attempt,"cancel_requested":true}))?;
        }
    }
    Ok(())
}

fn workspace(board: &Board, root: &Path, project: i64) -> Result<PathBuf> {
    let namespace = board.qwen_namespace()?;
    if namespace.len() != 32 || !namespace.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid board identity".into());
    }
    let work = root
        .join("qwen")
        .join(namespace)
        .join(project.to_string())
        .join("workspace");
    require_local(&work)?;
    fs::create_dir_all(&work)?;
    Ok(work)
}

fn run(
    board: &mut Board,
    root: &Path,
    id: i64,
    config_path: &Path,
    resume_task: Option<i64>,
) -> Result<()> {
    let task = board.task(id)?;
    let config = Config::load(config_path)?;
    let profile = config.profile(&task.task.profile)?;
    let profile_binding = format!(
        "{}\n{}\n{}",
        task.task.profile,
        profile.system,
        profile.tools.join(",")
    );
    let session = resume_task
        .map(|source| board.qwen_resume(source, task.task.project_id, &profile_binding, MODEL))
        .transpose()?;
    let work = workspace(board, root, task.task.project_id)?;
    let runtime = work.parent().ok_or("workspace has no runtime directory")?;
    if session.is_some() && !runtime.join("data/opencode/opencode.db").is_file() {
        return Err("the local OpenCode session database is missing".into());
    }
    for relative in ["config/opencode", "data", "state", "cache", "temp", "logs"] {
        let directory = runtime.join(relative);
        require_local(&directory)?;
        fs::create_dir_all(directory)?;
    }
    if ["opencode.json", "opencode.jsonc", ".opencode", ".env"]
        .iter()
        .any(|item| work.join(item).exists())
    {
        return Err("remove custom configuration from the managed Qwen workspace".into());
    }
    let prompt = prompt(&task)?;
    let engine = Engine(config.endpoint());
    let _slot = SingleRun::acquire()?;
    ready(engine, &config.limits)?;

    let baseline = engine.stats().ok();
    let mut secret = [0u8; 24];
    getrandom::fill(&mut secret).map_err(|error| io::Error::other(error.to_string()))?;
    let secret = secret
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let mut proxy = Proxy::start(
        engine,
        secret.clone(),
        MODEL.into(),
        profile.tools.clone(),
        config.limits.requests,
    )?;
    let client_config = runtime.join("config/opencode/opencode.json");
    require_local(&client_config)?;
    // The operator's OpenCode config remains outside these child-only XDG directories.
    let config_guard = Ephemeral(client_config);
    fs::write(
        &config_guard.0,
        serde_json::to_vec(&profile.document(proxy.address, &secret))?,
    )?;
    let mut client = client_command(&config, runtime, &work, &prompt, session.as_deref());
    let job = Job::new()?;
    let lease = (config.limits.total_seconds + config.limits.drain_seconds + 60) as u32;
    let attempt = board.qwen_claim(task.task.project_id, id, &profile_binding, MODEL, lease)?;
    let start = Instant::now();
    let adapter_start = adapter_sample();
    let execution = execute(
        board,
        &mut client,
        &job,
        &attempt,
        &proxy,
        engine,
        &config.limits,
        session,
    );

    // Stop both ends even if the client hangs or the database/output channel reports an error.
    let stopping = Instant::now();
    let stopped = job.stop(Duration::from_secs(5));
    proxy.close();
    let model_idle = wait_idle(engine, config.limits.drain_seconds);
    let measured = job.sample(0).ok();
    let drained = stopped.is_ok() && model_idle;
    let post = engine.stats().ok();
    let adapter_end = adapter_sample();
    let (mut outcome, mut reason, output, resource) = match execution {
        Ok(done) => (done.outcome, done.reason, done.output, done.resource),
        Err(error) => ("failed", error.to_string(), Output::default(), Value::Null),
    };
    if drained {
        let detail = if outcome == "submitted" {
            &output.text
        } else {
            &reason
        };
        let stored = board.qwen_finish(id, attempt.generation, outcome, detail)?;
        if stored != outcome && stored == "cancelled" {
            reason = "operator cancelled before result was committed".into();
        }
        outcome = stored;
    }
    let summary = json!({
        "type":"qwen_result", "task":id, "attempt":attempt.generation, "profile":task.task.profile,
        "outcome":if drained { outcome } else { "stop_unconfirmed" }, "reason":reason,
        "session_id":output.session, "client_tokens":output.tokens, "exchanges":proxy.snapshot(),
        "engine":engine_delta(baseline.as_ref(), post.as_ref()), "resources":resource,
        "adapter_cpu_100ns":adapter_start.zip(adapter_end).map(|(before, after)| after.1.saturating_sub(before.1)),
        "job_final":measured, "job_stop_ms":stopped.ok().map(millis), "engine_idle_confirmed":model_idle,
        "shutdown_ms":millis(stopping.elapsed()), "total_ms":millis(start.elapsed()),
    });
    let log_file = runtime
        .join("logs")
        .join(format!("{id}-{}.json", attempt.generation));
    require_local(&log_file)?;
    let log_result = fs::write(log_file, serde_json::to_vec_pretty(&summary)?);
    print(&summary)?;
    log_result?;
    if !drained {
        return Err(
            "could not confirm both the Windows tree and RustingStrata slot stopped".into(),
        );
    }
    if outcome == "failed" {
        return Err(reason.into());
    }
    Ok(())
}

struct Ephemeral(PathBuf);
impl Drop for Ephemeral {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn client_command(
    config: &Config,
    runtime: &Path,
    work: &Path,
    prompt: &str,
    session: Option<&str>,
) -> Command {
    let mut command = Command::new(&config.opencode);
    // Child-only state, prompt and provider configuration. Avoid inheriting custom OpenCode overrides.
    for (name, _) in env::vars_os() {
        let key = name.to_string_lossy().to_ascii_uppercase();
        if key.starts_with("OPENCODE_")
            || matches!(key.as_str(), "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY")
        {
            command.env_remove(name);
        }
    }
    for (name, folder) in [
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_STATE_HOME", "state"),
        ("TEMP", "temp"),
        ("TMP", "temp"),
    ] {
        command.env(name, runtime.join(folder));
    }
    command
        .current_dir(work)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args([
            "--standalone",
            "run",
            "--format",
            "json",
            "--archived",
            "--agent",
            AGENT,
            "--model",
            CLIENT_MODEL,
        ]);
    if let Some(session) = session {
        command.args(["--session", session]);
    } else {
        command.args(["--title", "AgentCore Team task"]);
    }
    command
        .args(["--", prompt])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn prompt(task: &TaskDetails) -> Result<String> {
    let fields = [
        ("Task", task.task.title.as_str()),
        ("Description", task.task.description.as_str()),
        ("Requirements", task.task.requirements.as_str()),
        ("Acceptance", task.task.acceptance.as_str()),
    ];
    let mut prompt = fields
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(label, value)| format!("{label}: {value}"))
        .collect::<Vec<_>>()
        .join("\n");
    if !task.paths.is_empty() {
        prompt.push_str("\nRelevant project paths: ");
        prompt.push_str(&task.paths.join(", "));
    }
    if prompt.encode_utf16().count() > 12_000 || prompt.contains('\0') {
        return Err("task prompt exceeds the Windows command-line budget".into());
    }
    Ok(prompt)
}

fn ready(engine: Engine, limits: &Limits) -> Result<()> {
    let start = Instant::now();
    let mut previous = "";
    loop {
        let state = match engine.status() {
            Ok(value) if value["status"] == "loading" => "warming",
            Ok(value)
                if value["status"] == "ok" && value["model"] == MODEL && value["slots"] == 1 =>
            {
                if value["waiting"] == 0 {
                    return Ok(());
                }
                "busy"
            }
            Ok(_) => "unknown",
            Err(error) => {
                print(&json!({"type":"phase","phase":"server_unavailable"}))?;
                return Err(error.into());
            }
        };
        if state != previous {
            print(&json!({"type":"phase","phase":state}))?;
            previous = state;
        }
        if start.elapsed() >= Duration::from_secs(limits.ready_seconds) {
            return Err("RustingStrata did not confirm a ready idle Qwen slot".into());
        }
        thread::sleep(Duration::from_millis(500));
    }
}

fn wait_idle(engine: Engine, seconds: u64) -> bool {
    let start = Instant::now();
    loop {
        if engine.idle(MODEL).unwrap_or(false) {
            return true;
        }
        if start.elapsed() >= Duration::from_secs(seconds) {
            return false;
        }
        thread::sleep(Duration::from_millis(250));
    }
}

struct Execution {
    outcome: &'static str,
    reason: String,
    output: Output,
    resource: Value,
}

#[allow(clippy::too_many_arguments)]
fn execute(
    board: &mut Board,
    command: &mut Command,
    job: &Job,
    attempt: &Attempt,
    proxy: &Proxy,
    engine: Engine,
    limits: &Limits,
    session: Option<String>,
) -> Result<Execution> {
    let start = Instant::now();
    let mut child = job.spawn(command)?;
    let spawn_ms = millis(start.elapsed());
    let (sender, receiver) = mpsc::sync_channel(16);
    let stdout = read_pipe(
        child.stdout.take().ok_or("missing OpenCode stdout")?,
        limits.event_bytes,
        true,
        sender.clone(),
    )?;
    let stderr = read_pipe(
        child.stderr.take().ok_or("missing OpenCode stderr")?,
        limits.event_bytes,
        false,
        sender,
    )?;
    let mut state = Monitor::new(start);
    state.output.session = session;
    let reason = state.poll(
        board, &mut child, job, attempt, proxy, engine, limits, &receiver,
    );
    drop(receiver);
    let stopped = job.stop(Duration::from_secs(5));
    proxy_shutdown_wait(&mut child, stopped.is_ok(), stdout, stderr);
    let (outcome, reason) = match reason {
        Ok((outcome, reason)) if stopped.is_ok() => (outcome, reason),
        Ok(_) => ("failed", "could not stop Windows process tree"),
        Err(error) => return Err(error),
    };
    Ok(Execution {
        outcome,
        reason: reason.into(),
        output: state.output,
        resource: json!({"spawn_ms":spawn_ms, "first_event_ms":state.first_event_ms,
            "last_event_ms":state.last_event_ms, "job_stop_ms":stopped.ok().map(millis),
            "max_tree_ws":state.max_ws, "max_prefill_ws":state.prefill_ws,
            "max_generation_ws":state.generation_ws, "max_waiting_ws":state.waiting_ws,
            "max_cli_ws":state.cli_ws, "adapter_max_ws":state.adapter_ws, "peak_processes":state.processes}),
    })
}

fn proxy_shutdown_wait(
    child: &mut Child,
    stopped: bool,
    stdout: thread::JoinHandle<()>,
    stderr: thread::JoinHandle<()>,
) {
    if stopped {
        let _ = child.wait();
        let _ = stdout.join();
        let _ = stderr.join();
    }
}

struct Monitor {
    output: Output,
    start: Instant,
    last_progress: Instant,
    next_sample: Instant,
    next_control: Instant,
    last_stats: (u64, u64, u64),
    first_event_ms: Option<u64>,
    last_event_ms: Option<u64>,
    max_ws: Option<u64>,
    prefill_ws: Option<u64>,
    generation_ws: Option<u64>,
    waiting_ws: Option<u64>,
    cli_ws: Option<u64>,
    adapter_ws: Option<u64>,
    processes: u32,
    phase: &'static str,
    context: u64,
    pending_request_bytes: u64,
}

impl Monitor {
    fn new(start: Instant) -> Self {
        Self {
            output: Output::default(),
            start,
            last_progress: start,
            next_sample: start,
            next_control: start,
            last_stats: (0, 0, 0),
            first_event_ms: None,
            last_event_ms: None,
            max_ws: None,
            prefill_ws: None,
            generation_ws: None,
            waiting_ws: None,
            cli_ws: None,
            adapter_ws: None,
            processes: 0,
            phase: "unknown",
            context: 0,
            pending_request_bytes: 0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn poll(
        &mut self,
        board: &mut Board,
        child: &mut Child,
        job: &Job,
        attempt: &Attempt,
        proxy: &Proxy,
        engine: Engine,
        limits: &Limits,
        receiver: &mpsc::Receiver<Message>,
    ) -> Result<(&'static str, &'static str)> {
        let mut closed = 0;
        let mut persisted = false;
        let mut exited = None;
        print(
            &json!({"type":"qwen_started","task":attempt.task_id,"attempt":attempt.generation,"pid":child.id(),"phase":"unknown"}),
        )?;
        loop {
            if self.start.elapsed() >= Duration::from_secs(limits.total_seconds) {
                return Ok(("failed", "total Qwen attempt timeout"));
            }
            if Instant::now() >= self.next_control {
                if board.qwen_cancel_requested(attempt.task_id, attempt.generation)? {
                    return Ok(("cancelled", "operator cancelled"));
                }
                self.next_control = Instant::now() + Duration::from_millis(250);
            }
            if Instant::now() >= self.next_sample {
                let exchanges = proxy.snapshot();
                let request = exchanges.len();
                self.pending_request_bytes = exchanges
                    .last()
                    .filter(|exchange| exchange.duration_ms.is_none())
                    .map_or(0, |exchange| exchange.request_bytes as u64);
                if request as u64 > self.last_stats.0 {
                    self.last_progress = Instant::now();
                }
                let stats = engine.stats().ok();
                let fallback = if stats.is_none() {
                    match engine.status() {
                        Err(_) => "server_unavailable",
                        Ok(status) if status["status"] == "loading" => "warming",
                        Ok(_) => "unknown",
                    }
                } else {
                    "unknown"
                };
                self.adapter_ws = self.adapter_ws.max(adapter_sample().map(|sample| sample.0));
                self.observe_engine(
                    stats.as_ref(),
                    fallback,
                    request as u64,
                    job.sample(child.id()).ok(),
                )?;
                self.next_sample = Instant::now() + Duration::from_millis(500);
            }
            let budget = phase_budget(self.phase, self.context, self.pending_request_bytes, limits);
            if self.last_progress.elapsed() >= Duration::from_secs(budget) {
                return Ok((
                    "failed",
                    "Qwen made no observable progress within its phase budget",
                ));
            }
            if exited.is_none() {
                exited = child.try_wait()?;
            }
            if let Some(state) = exited {
                if !state.success() {
                    return Ok(("failed", "OpenCode exited unsuccessfully"));
                }
                if closed == 2 {
                    return Ok(if self.output.valid() {
                        ("submitted", "OpenCode completed")
                    } else {
                        ("failed", "OpenCode exited without a complete response")
                    });
                }
                if job.active()? != 0 && closed < 2 {
                    // Closing the tree also closes inherited pipe handles after the root exits.
                    job.stop(Duration::from_secs(5))?;
                }
            }
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(Message::Event(value)) => {
                    let elapsed = millis(self.start.elapsed());
                    self.first_event_ms.get_or_insert(elapsed);
                    self.last_event_ms = Some(elapsed);
                    let progress = match self.output.observe(
                        &value,
                        limits.report_bytes,
                        limits.repeated_errors,
                    ) {
                        Ok(progress) => progress,
                        Err(error) => return Ok(("failed", error)),
                    };
                    if progress {
                        self.last_progress = Instant::now();
                    }
                    if !persisted
                        && self.output.seen_session
                        && let Some(id) = self.output.session.as_deref()
                    {
                        board.qwen_session(attempt.task_id, attempt.generation, id)?;
                        persisted = true;
                    }
                    if value["type"] == "tool_use" {
                        print(
                            &json!({"type":"tool_observation","phase":"tools","elapsed_ms":elapsed,
                            "tool":value["part"]["tool"],"status":value["part"]["state"]["status"]}),
                        )?;
                    }
                    print(&json!({"type":"opencode","event":value}))?;
                }
                Ok(Message::Invalid(error)) => return Ok(("failed", error)),
                Ok(Message::Closed) => closed += 1,
                Err(RecvTimeoutError::Disconnected) => {
                    closed = 2;
                    thread::sleep(Duration::from_millis(20));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn observe_engine(
        &mut self,
        stats: Option<&Value>,
        fallback: &'static str,
        requests: u64,
        sample: Option<Sample>,
    ) -> Result<()> {
        let mut progress = (requests, 0, 0);
        self.context = 0;
        let phase = if self.output.tool {
            "tools"
        } else if let Some(stats) = stats {
            self.context = stats["live_prompt"].as_u64().unwrap_or_default();
            progress.1 = stats["live_prompt_read"].as_u64().unwrap_or_default();
            progress.2 = stats["live_tokens"].as_u64().unwrap_or_default();
            match stats["state"].as_str() {
                Some("loading" | "warming") => "warming",
                Some("prefill" | "reading") => "prefill",
                Some("decode" | "generating" | "generation") => "generating",
                _ if progress.2 > 0 => "generating",
                _ if self.context > 0
                    && progress.1 < self.context
                    && stats["busy"].as_u64().unwrap_or(0) > 0 =>
                {
                    "prefill"
                }
                _ => "unknown",
            }
        } else {
            fallback
        };
        if progress.0 > self.last_stats.0
            || progress.1 > self.last_stats.1
            || progress.2 > self.last_stats.2
        {
            self.last_progress = Instant::now();
        }
        if phase != self.phase {
            print(
                &json!({"type":"phase","phase":phase,"elapsed_ms":millis(self.start.elapsed()),
                "engine_state":stats.and_then(|data| data["state"].as_str())}),
            )?;
            self.phase = phase;
        }
        self.last_stats = progress;
        if let Some(sample) = sample {
            self.max_ws = self.max_ws.max(sample.working_set_bytes);
            self.cli_ws = self.cli_ws.max(sample.cli_working_set_bytes);
            self.processes = self.processes.max(sample.processes);
            let bucket = match phase {
                "generating" => &mut self.generation_ws,
                "prefill" => &mut self.prefill_ws,
                _ => &mut self.waiting_ws,
            };
            *bucket = (*bucket).max(sample.working_set_bytes);
        }
        Ok(())
    }
}

fn phase_budget(phase: &str, context: u64, pending_bytes: u64, limits: &Limits) -> u64 {
    let extended = |size: u64| {
        limits
            .first_progress_seconds
            .max(size.div_ceil(limits.min_prefill_tokens_per_second))
    };
    match phase {
        "prefill" => extended(context),
        "generating" | "tools" => limits.stall_seconds,
        // Without token telemetry allow for a large request before the first result.
        // The hard attempt deadline still applies.
        _ => extended(pending_bytes),
    }
}

fn engine_delta(before: Option<&Value>, after: Option<&Value>) -> Value {
    let delta = |field: &str| {
        after?
            .get(field)?
            .as_u64()?
            .checked_sub(before?.get(field)?.as_u64()?)
    };
    let count = delta("requests");
    let mut recent = Vec::new();
    if let Some((count, items)) = count.zip(after.and_then(|a| a["recent"].as_array())) {
        // Server data is shared. Only copy numeric timing, counters and the terminal reason.
        let count = usize::try_from(count).unwrap_or(0).min(32);
        for item in items.iter().skip(items.len().saturating_sub(count)) {
            let mut selected = serde_json::Map::new();
            if let Some(fields) = item.as_object() {
                for (key, value) in fields {
                    if value.is_number()
                        || matches!(key.as_str(), "finish" | "finish_reason" | "state")
                            && value.is_string()
                    {
                        selected.insert(key.clone(), value.clone());
                    }
                }
            }
            recent.push(selected);
        }
    }
    json!({"requests":count, "prompt_tokens":delta("prompt_tokens"),
        "cached_tokens":delta("cached_tokens"),"completion_tokens":delta("completion_tokens"),"recent":recent})
}

fn print(value: &Value) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentcore_team::NewTask;
    use std::net::{Ipv4Addr, TcpListener};

    #[test]
    fn engine_delta_uses_only_recent_requests_made_after_baseline() {
        let before = json!({"requests":1,"prompt_tokens":12});
        let after = json!({"requests":2,"prompt_tokens":42,"recent":[
            {"prompt_tokens":12,"finish":"stop"},{"prompt_tokens":30,"finish":"cut"}
        ]});
        let result = engine_delta(Some(&before), Some(&after));
        assert_eq!(result["prompt_tokens"], 30);
        assert_eq!(
            result["recent"],
            json!([{"prompt_tokens":30,"finish":"cut"}])
        );
    }

    #[test]
    fn long_prefill_uses_context_budget_and_generation_uses_stall_budget() {
        let limits = Limits {
            first_progress_seconds: 10,
            stall_seconds: 5,
            ..Limits::default()
        };
        assert_eq!(phase_budget("prefill", 8192, 0, &limits), 2048);
        assert_eq!(phase_budget("unknown", 0, 1000, &limits), 250);
        assert_eq!(phase_budget("generating", 8192, 0, &limits), 5);
        assert_eq!(phase_budget("unknown", 0, 0, &limits), 10);
    }

    #[test]
    fn unavailable_engine_fails_preflight() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let engine = Engine(listener.local_addr().unwrap());
        drop(listener);
        assert!(
            ready(
                engine,
                &Limits {
                    ready_seconds: 1,
                    ..Limits::default()
                }
            )
            .is_err()
        );
    }

    fn fake_process(script: &str, total: u64) -> (Execution, u32) {
        let temp = tempfile::tempdir().unwrap();
        let mut board = Board::open(temp.path().join("board.sqlite3")).unwrap();
        let project = board.create_project("test").unwrap().id;
        let id = board
            .create_task(NewTask {
                project_id: project,
                title: "test",
                description: "",
                requirements: "",
                acceptance: "",
                priority: 0,
                difficulty: "easy",
                profile: "analyzer",
                assignee: None,
                max_attempts: 2,
                paths: &[],
            })
            .unwrap();
        board.confirm(id).unwrap();
        let attempt = board
            .qwen_claim(project, id, "analyzer", MODEL, 30)
            .unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let engine = Engine(listener.local_addr().unwrap());
        drop(listener);
        let proxy = Proxy::start(engine, "test".into(), MODEL.into(), vec![], 3).unwrap();
        let job = Job::new().unwrap();
        let limits = Limits {
            total_seconds: total,
            ..Limits::default()
        };
        let mut client = Command::new("powershell.exe");
        client
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                script,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let execution = execute(
            &mut board,
            &mut client,
            &job,
            &attempt,
            &proxy,
            engine,
            &limits,
            None,
        )
        .unwrap();
        (execution, job.active().unwrap())
    }

    #[test]
    fn hung_client_times_out_and_is_stopped() {
        let (execution, processes) = fake_process("Start-Sleep -Seconds 30", 1);
        assert_eq!(execution.outcome, "failed");
        assert_eq!(execution.reason, "total Qwen attempt timeout");
        assert_eq!(processes, 0);
    }

    #[test]
    fn crashed_client_does_not_make_a_submitted_task() {
        let (execution, processes) = fake_process("exit 9", 10);
        assert_eq!(execution.outcome, "failed");
        assert_eq!(execution.reason, "OpenCode exited unsuccessfully");
        assert_eq!(processes, 0);
    }
}
