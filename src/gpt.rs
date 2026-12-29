use crate::{
    emit,
    qwen::{
        events::{Message, read_pipe},
        require_local,
        windows::{Job, adapter_sample},
    },
};
use agentcore_team::{Board, plan::Plan};
use clap::Subcommand;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

const MODEL: &str = "gpt-5.6-luna";
const LIMIT: usize = 128 * 1024;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub(crate) enum Action {
    Run {
        project: i64,
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        plan: bool,
    },
    Resume {
        run: i64,
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        prompt: String,
    },
    Show {
        run: i64,
    },
    Cancel {
        run: i64,
    },
    ImportPlan {
        run: i64,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    codex: PathBuf,
    #[serde(default = "default_model")]
    model: String,
    #[serde(default = "default_timeout")]
    timeout_seconds: u64,
}

fn default_model() -> String {
    MODEL.into()
}
fn default_timeout() -> u64 {
    180
}

impl Config {
    fn load(path: &Path) -> Result<Self> {
        let file = fs::File::open(path)?;
        if file.metadata()?.len() > 16 * 1024 {
            return Err("Codex config exceeds 16 KiB".into());
        }
        let config: Self = serde_json::from_reader(file)?;
        if config.model != MODEL {
            return Err("unconfirmed Codex model ID".into());
        }
        if !config.codex.is_absolute()
            || !config.codex.is_file()
            || !config
                .codex
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err("configure the absolute path to the native Codex exe".into());
        }
        if !(1..=3600).contains(&config.timeout_seconds) {
            return Err("invalid Codex timeout".into());
        }
        Ok(config)
    }

    fn client(&self) -> Command {
        let mut command = Command::new(&self.codex);
        for key in [
            "OPENAI_API_KEY",
            "CODEX_API_KEY",
            "OPENAI_BASE_URL",
            "CODEX_BASE_URL",
        ] {
            command.env_remove(key);
        }
        command
    }
}

pub(crate) fn command(board: &mut Board, action: Action, local: &Path) -> Result<()> {
    match action {
        Action::Show { run } => emit(&board.gpt_run(run)?)?,
        Action::Cancel { run } => {
            board.gpt_cancel(run)?;
            emit(&json!({"run":run,"cancel_requested":true}))?;
        }
        Action::ImportPlan { run } => emit(&json!({"run":run,"tasks":board.gpt_import(run)?}))?,
        Action::Run {
            project,
            config,
            prompt,
            plan,
        } => run(
            board,
            local,
            project,
            &Config::load(&config)?,
            &prompt,
            plan,
            None,
        )?,
        Action::Resume {
            run: id,
            config,
            prompt,
        } => {
            let source = board.gpt_run(id)?;
            run(
                board,
                local,
                source.project_id,
                &Config::load(&config)?,
                &prompt,
                source.kind == "plan",
                Some(id),
            )?;
        }
    }
    Ok(())
}

fn auth(config: &Config, workspace: &Path) -> Result<()> {
    let job = Job::new()?;
    let mut child = job.spawn(
        config
            .client()
            .current_dir(workspace)
            .args(["login", "status"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null()),
    )?;
    let output = child.stdout.take().ok_or("missing auth output")?;
    let err = child.stderr.take().ok_or("missing auth diagnostics")?;
    let stdout = diagnostic(output);
    let stderr = diagnostic(err);
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() >= Duration::from_secs(8) {
            return Err("Codex authorization check timed out".into());
        }
        thread::sleep(Duration::from_millis(40));
    };
    job.stop(Duration::from_secs(5))?;
    let stdout = stdout.join().map_err(|_| "authorization reader failed")??;
    let stderr = stderr.join().map_err(|_| "authorization reader failed")??;
    if status.success()
        && [stdout, stderr].iter().any(|text| {
            text.lines()
                .any(|line| line.trim() == "Logged in using ChatGPT")
        })
    {
        Ok(())
    } else {
        Err("Codex ChatGPT authorization required".into())
    }
}

fn diagnostic(pipe: impl Read + Send + 'static) -> thread::JoinHandle<io::Result<String>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > LIMIT {
            return Err(io::Error::other("Codex diagnostic limit exceeded"));
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    })
}

const PLAN_INSTRUCTION: &str = "Return only a structured implementation plan. Use unique lowercase keys with digits or hyphens, depends_on keys within the plan, and relative forward-slash paths. Include a concrete acceptance list for every task. Use an empty paths array where no file access is needed. Do not use any tools.\n\nRequirements:\n";

fn schema() -> Value {
    let array = json!({"type":"array","items":{"type":"string"}});
    json!({"type":"object","additionalProperties":false,"required":["tasks"],"properties":{
        "tasks":{"type":"array","items":{"type":"object","additionalProperties":false,
            "required":["key","title","description","difficulty","paths","acceptance","depends_on"],
            "properties":{"key":{"type":"string"},"title":{"type":"string"},
                "description":{"type":"string"},"difficulty":{"type":"string","enum":["easy","medium","hard","critical"]},
                "paths":array,"acceptance":array,"depends_on":array}}}
    }})
}

fn run(
    board: &mut Board,
    local: &Path,
    project: i64,
    config: &Config,
    prompt: &str,
    plan: bool,
    source: Option<i64>,
) -> Result<()> {
    if prompt.trim().is_empty() || prompt.contains('\0') || prompt.len() > 12_000 {
        return Err("supply a nonempty prompt of at most 12000 UTF-8 bytes".into());
    }
    if !board.projects()?.iter().any(|entry| entry.id == project) {
        return Err("project not found".into());
    }
    let base = local
        .join("gpt")
        .join(board.qwen_namespace()?)
        .join(project.to_string());
    let workspace = base.join("workspace");
    require_local(&workspace)?;
    fs::create_dir_all(&workspace)?;
    auth(config, &workspace)?;
    let id = board.gpt_start(
        project,
        &config.model,
        if plan { "plan" } else { "text" },
        source,
    )?;
    let expected = board.gpt_run(id)?.thread_id;
    let execution = (|| {
        let mut cmd = config.client();
        cmd.current_dir(&workspace).args([
            "-c",
            "approval_policy=\"never\"",
            "exec",
            "--ignore-user-config",
            "--sandbox",
            "read-only",
            "--skip-git-repo-check",
            "--json",
            "--model",
            &config.model,
        ]);
        if plan {
            let path = base.join(format!("plan-{id}.json"));
            require_local(&path)?;
            fs::write(&path, serde_json::to_vec(&schema())?)?;
            cmd.arg("--output-schema").arg(path);
        }
        if let Some(thread) = &expected {
            cmd.args(["resume", thread]);
        }
        let prompt = format!(
            "{}{prompt}",
            if plan {
                PLAN_INSTRUCTION
            } else {
                "Respond to the supplied task without using tools.\n\n"
            }
        );
        cmd.arg(prompt)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null());
        supervise(
            board,
            id,
            &mut cmd,
            expected.as_deref(),
            config.timeout_seconds,
        )
    })();
    let (mut output, metrics) = match execution {
        Ok(result) => result,
        Err(_) => (
            Output {
                status: "execution_error",
                ..Output::default()
            },
            Value::Null,
        ),
    };
    if plan && output.status == "completed" && Plan::parse(&output.text).is_err() {
        output.status = "invalid_plan";
    }
    let record = board.gpt_finish(id, output.status, Some(&output.text), &metrics)?;
    emit(&json!({"type":"gpt_result","run":record}))?;
    match record.status.as_str() {
        "completed" | "cancelled" => Ok(()),
        status => Err(format!("Codex run {id}: {status}").into()),
    }
}

struct Output {
    status: &'static str,
    signal: &'static str,
    text: String,
    seen: bool,
    completed: bool,
    failed: bool,
    usage: Value,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            status: "execution_error",
            signal: "execution_error",
            text: String::new(),
            seen: false,
            completed: false,
            failed: false,
            usage: Value::Null,
        }
    }
}

fn classify(message: &str) -> &'static str {
    let message = message.to_ascii_lowercase();
    if [
        "usage_limit_reached",
        "usage_limit_exceeded",
        "usage limit",
        "subscription limit",
        "credit balance",
    ]
    .iter()
    .any(|value| message.contains(value))
    {
        "subscription_limit"
    } else if [
        "model_not_found",
        "model_not_in_accessible_catalog",
        "model_not_supported",
        "unsupported model",
    ]
    .iter()
    .any(|value| message.contains(value))
    {
        "model_unavailable"
    } else if ["429", "rate_limit"]
        .iter()
        .any(|value| message.contains(value))
    {
        "rate_limited"
    } else if [
        "connection refused",
        "stream disconnected",
        "error sending request",
        "connection reset",
        "network",
        "dns",
        "timed out",
        "tls",
        "transport",
    ]
    .iter()
    .any(|value| message.contains(value))
    {
        "network_error"
    } else {
        "execution_error"
    }
}

fn observe(output: &mut Output, event: &Value) -> Result<Option<&'static str>> {
    match event["type"].as_str() {
        Some("thread.started") => output.seen = true,
        Some("turn.completed") => {
            output.completed = true;
            let usage = &event["usage"];
            output.usage = json!({"input_tokens":usage["input_tokens"].as_u64(),
                "cached_input_tokens":usage["cached_input_tokens"].as_u64(),
                "output_tokens":usage["output_tokens"].as_u64(),
                "reasoning_output_tokens":usage["reasoning_output_tokens"].as_u64()});
        }
        Some("item.completed") if event["item"]["type"] == "agent_message" => {
            let text = event["item"]["text"]
                .as_str()
                .ok_or("missing agent message text")?;
            if text.len() > LIMIT {
                return Err("Codex result exceeds output limit".into());
            }
            output.text = text.into();
        }
        Some("error" | "turn.failed") => {
            output.failed |= event["type"] == "turn.failed";
            let signal = classify(&event.to_string());
            if output.signal == "execution_error"
                || signal == "subscription_limit"
                || signal == "model_unavailable"
            {
                output.signal = signal;
            }
            return Ok(Some(signal));
        }
        _ => {}
    }
    Ok(None)
}

fn valid_thread(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn supervise(
    board: &mut Board,
    id: i64,
    cmd: &mut Command,
    expected: Option<&str>,
    timeout: u64,
) -> Result<(Output, Value)> {
    let start = Instant::now();
    let before = adapter_sample();
    let job = Job::new()?;
    let mut child = job.spawn(cmd)?;
    let spawn_ms = start.elapsed().as_millis();
    let (send, recv) = mpsc::sync_channel(16);
    let reader = read_pipe(
        child.stdout.take().ok_or("missing Codex output")?,
        LIMIT,
        true,
        send,
    )?;
    let stderr = diagnostic(child.stderr.take().ok_or("missing Codex diagnostics")?);
    let mut output = Output::default();
    let mut max_tree = None;
    let mut max_adapter = None;
    let mut max_cli = None;
    let mut first_event = None;
    let mut sample = start;
    let mut root_exit = None;
    let mut pipe_closed = false;
    let mut thread = expected.map(str::to_string);
    let mut total_bytes = 0usize;
    let loop_result = (|| -> Result<&'static str> {
        emit(&json!({"type":"gpt_started","run":id,"pid":child.id()}))?;
        loop {
            if board.gpt_cancel_requested(id)? {
                return Ok("cancelled");
            }
            if start.elapsed() >= Duration::from_secs(timeout) {
                return Ok("timeout");
            }
            if sample.elapsed() >= Duration::from_millis(250) || max_tree.is_none() {
                if let Ok(value) = job.sample(child.id()) {
                    max_tree = max_tree.max(value.working_set_bytes);
                    max_cli = max_cli.max(value.cli_working_set_bytes);
                }
                max_adapter = max_adapter.max(adapter_sample().map(|value| value.0));
                sample = Instant::now();
            }
            if root_exit.is_none() {
                root_exit = child.try_wait()?;
                if root_exit.is_some() && job.active()? != 0 {
                    job.stop(Duration::from_secs(5))?;
                }
            }
            if let Some(exit) = root_exit
                && pipe_closed
            {
                return Ok(
                    if exit.success()
                        && output.completed
                        && !output.failed
                        && output.seen
                        && !output.text.trim().is_empty()
                    {
                        "completed"
                    } else {
                        output.signal
                    },
                );
            }
            match recv.recv_timeout(Duration::from_millis(100)) {
                Ok(Message::Event(event)) => {
                    first_event.get_or_insert(start.elapsed().as_millis());
                    total_bytes += event.to_string().len();
                    if total_bytes > LIMIT * 8 {
                        return Ok("output_limit");
                    }
                    if event["type"] == "thread.started" {
                        let Some(value) = event["thread_id"]
                            .as_str()
                            .filter(|value| valid_thread(value))
                        else {
                            return Ok("invalid_output");
                        };
                        if thread.as_deref().is_some_and(|previous| previous != value) {
                            return Ok("invalid_output");
                        }
                        if !output.seen {
                            board.gpt_thread(id, value)?;
                        }
                        thread = Some(value.into());
                    }
                    match observe(&mut output, &event) {
                        Ok(Some(category)) => emit(
                            &json!({"type":"codex","event":{"type":event["type"],"category":category}}),
                        )?,
                        Ok(None) => emit(&json!({"type":"codex","event":event}))?,
                        Err(_) => return Ok("invalid_output"),
                    }
                }
                Ok(Message::Invalid(_)) => return Ok("invalid_output"),
                Ok(Message::Closed) | Err(RecvTimeoutError::Disconnected) => {
                    pipe_closed = true;
                    thread::sleep(Duration::from_millis(30));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    })();
    drop(recv);
    let stopped = job.stop(Duration::from_secs(5));
    output.status = if stopped.is_err() {
        "stop_unconfirmed"
    } else {
        loop_result.unwrap_or("execution_error")
    };
    if stopped.is_ok() {
        let _ = child.wait();
        let _ = reader.join();
        match stderr.join() {
            Ok(Ok(text)) if output.status == "execution_error" => output.status = classify(&text),
            Ok(Err(_)) if output.status == "completed" => output.status = "output_limit",
            _ => {}
        }
    }
    let metrics = json!({"usage":output.usage,"total_ms":start.elapsed().as_millis(),"spawn_ms":spawn_ms,
        "first_event_ms":first_event,"stop_ms":stopped.ok().map(|value|value.as_millis()),"job_final":job.sample(0).ok(),
        "codex_tree_max_ws":max_tree,"codex_cli_max_ws":max_cli,"adapter_max_ws":max_adapter,
        "adapter_cpu_100ns":before.zip(adapter_sample()).map(|(before,after)|after.1.saturating_sub(before.1))});
    Ok((output, metrics))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_provider_and_transport_errors_without_guessing_subscription() {
        for (error, expected) in [
            ("usage_limit_reached", "subscription_limit"),
            (
                "{\"code\":\"model_not_found\",\"status\":400}",
                "model_unavailable",
            ),
            ("HTTP 429 Too Many Requests", "rate_limited"),
            ("error sending request: connection reset", "network_error"),
            ("sandbox process exited", "execution_error"),
        ] {
            let mut output = Output::default();
            observe(&mut output, &json!({"type":"error","message":error})).unwrap();
            observe(
                &mut output,
                &json!({"type":"turn.failed","error":{"message":"run failed"}}),
            )
            .unwrap();
            assert_eq!(output.signal, expected);
            assert!(output.failed);
        }
    }

    #[test]
    fn usage_retains_observed_counts_and_missing_fields() {
        let mut output = Output::default();
        observe(&mut output,&json!({"type":"turn.completed","usage":{
            "input_tokens":100,"cached_input_tokens":70,"output_tokens":30,"reasoning_output_tokens":10
        }})).unwrap();
        assert_eq!(output.usage["reasoning_output_tokens"], 10);
        assert_eq!(output.usage["cached_input_tokens"], 70);
        observe(
            &mut output,
            &json!({"type":"turn.completed","usage":{"input_tokens":10}}),
        )
        .unwrap();
        assert!(output.usage["output_tokens"].is_null());
        assert!(output.usage["cached_input_tokens"].is_null());
    }

    fn process(script: &str, timeout: u64, cancel: bool) -> (Output, Value) {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("bd.sqlite3");
        let mut board = Board::open(&file).unwrap();
        let project = board.create_project("mock").unwrap().id;
        let id = board.gpt_start(project, MODEL, "text", None).unwrap();
        let worker = cancel.then(|| {
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(500));
                Board::open(file).unwrap().gpt_cancel(id).unwrap();
            })
        });
        let mut client = Command::new("powershell.exe");
        client
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let result = supervise(&mut board, id, &mut client, None, timeout).unwrap();
        if let Some(worker) = worker {
            worker.join().unwrap();
        }
        result
    }

    #[test]
    fn simulated_process_streams_success_and_persists_metrics() {
        let (output, metrics) = process(
            r#"
          [Console]::WriteLine('{"type":"thread.started","thread_id":"12345678-1234-1234-1234-123456789abc"}')
          [Console]::WriteLine('{"type":"item.completed","item":{"type":"agent_message","text":"ORCHID"}}')
          [Console]::WriteLine('{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":1}}')
        "#,
            10,
            false,
        );
        assert_eq!(output.status, "completed");
        assert_eq!(output.text, "ORCHID");
        assert_eq!(metrics["usage"]["input_tokens"], 10);
        assert_eq!(metrics["job_final"]["processes"], 0);
    }

    #[test]
    fn cancelled_and_timed_out_processes_leave_no_tree() {
        let (output, metrics) = process("Start-Sleep -Seconds 30", 10, true);
        assert_eq!(output.status, "cancelled");
        assert_eq!(metrics["job_final"]["processes"], 0);
        let (output, metrics) = process("Start-Sleep -Seconds 30", 1, false);
        assert_eq!(output.status, "timeout");
        assert_eq!(metrics["job_final"]["processes"], 0);
    }
}
