use agentcore_team::{Board, Decision, NewTask};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::json;
use std::{
    env, fs,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

#[cfg(windows)]
mod gpt;
#[cfg(windows)]
mod qwen;

#[derive(Parser)]
#[command(version, about = "Local task board for AgentCore Team")]
struct Cli {
    /// Path to the SQLite file. Defaults to the user's local data directory.
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create or list projects.
    #[command(subcommand)]
    Project(ProjectCommand),
    /// Manage tasks, queue entries and attempts.
    #[command(subcommand)]
    Task(TaskCommand),
    /// Run one task on the local Qwen agent.
    #[cfg(windows)]
    #[command(subcommand)]
    Qwen(qwen::Action),
    /// Run Codex or import a reviewed plan.
    #[cfg(windows)]
    #[command(subcommand)]
    Gpt(gpt::Action),
}

#[derive(Subcommand)]
enum ProjectCommand {
    Create { name: String },
    List,
}

#[derive(Subcommand)]
enum TaskCommand {
    Create(CreateTask),
    List {
        project: i64,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    Show {
        id: i64,
    },
    Depend {
        id: i64,
        prerequisite: i64,
        /// Remove the edge instead of adding it.
        #[arg(long)]
        remove: bool,
    },
    Confirm {
        id: i64,
    },
    Reject {
        id: i64,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Claim the highest-priority eligible task. Returns null when the queue is empty.
    Claim {
        project: i64,
        #[arg(long)]
        agent: String,
        #[arg(long, default_value_t = 300)]
        lease_seconds: u32,
    },
    Renew {
        #[command(flatten)]
        attempt: OwnedAttempt,
        #[arg(long, default_value_t = 300)]
        lease_seconds: u32,
    },
    Submit {
        #[command(flatten)]
        attempt: OwnedAttempt,
        #[arg(long)]
        report: String,
    },
    Fail {
        #[command(flatten)]
        attempt: OwnedAttempt,
        #[arg(long)]
        reason: String,
    },
    Review {
        id: i64,
        #[arg(long)]
        attempt: i64,
        #[arg(long, value_enum)]
        decision: ReviewDecision,
        #[arg(long)]
        note: Option<String>,
    },
    Transfer {
        #[command(flatten)]
        task: InterruptTask,
        #[arg(long)]
        to: String,
    },
    Cancel {
        #[command(flatten)]
        task: InterruptTask,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Return an expired attempt to the queue after its worker has stopped.
    Recover {
        id: i64,
        #[arg(long)]
        attempt: i64,
        /// Confirm that this attempt's previous worker has stopped.
        #[arg(long, required = true)]
        stopped: bool,
    },
    History {
        id: i64,
        /// Return events with IDs greater than this value.
        #[arg(long, default_value_t = 0)]
        after: i64,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
}

#[derive(Args)]
struct CreateTask {
    project: i64,
    title: String,
    #[arg(long, default_value = "")]
    description: String,
    #[arg(long, default_value = "")]
    requirements: String,
    #[arg(long, default_value = "")]
    acceptance: String,
    #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
    priority: i32,
    #[arg(long, default_value = "medium", value_parser = ["easy", "medium", "hard", "critical"])]
    difficulty: String,
    #[arg(long, default_value = "developer",
        value_parser = ["analyzer", "planner", "developer", "reviewer", "tester", "fixer"])]
    profile: String,
    #[arg(long)]
    assignee: Option<String>,
    #[arg(long, default_value_t = 3)]
    max_attempts: u8,
    /// Allowed project-relative path. Repeat the flag for multiple paths.
    #[arg(long)]
    path: Vec<String>,
}

#[derive(Args)]
struct OwnedAttempt {
    id: i64,
    #[arg(long)]
    attempt: i64,
    #[arg(long)]
    agent: String,
}

#[derive(Args)]
struct InterruptTask {
    id: i64,
    /// Current attempt generation. Required if the task is running.
    #[arg(long)]
    attempt: Option<i64>,
    /// Confirm that the current worker has stopped. Required if the task is running.
    #[arg(long)]
    stopped: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum ReviewDecision {
    Approve,
    Changes,
}

fn main() -> ExitCode {
    if let Err(error) = run(Cli::parse()) {
        eprintln!("error: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let path = match cli.db {
        Some(path) => path,
        None => {
            let directory = data_directory().ok_or("no user data directory; pass --db")?;
            fs::create_dir_all(&directory)?;
            directory.join("board.sqlite3")
        }
    };
    #[cfg(windows)]
    if matches!(&cli.command, Command::Qwen(_) | Command::Gpt(_)) {
        qwen::require_local(&path)?;
    }
    let mut board = Board::open(path)?;
    match cli.command {
        Command::Project(ProjectCommand::Create { name }) => emit(&board.create_project(&name)?)?,
        Command::Project(ProjectCommand::List) => emit(&board.projects()?)?,
        Command::Task(command) => run_task(&mut board, command)?,
        #[cfg(windows)]
        Command::Gpt(action) => gpt::command(
            &mut board,
            action,
            &data_directory().ok_or("no local data directory for Codex")?,
        )?,
        #[cfg(windows)]
        Command::Qwen(action) => qwen::command(
            &mut board,
            action,
            &data_directory().ok_or("no local data directory for Qwen")?,
        )?,
    }
    Ok(())
}

fn run_task(board: &mut Board, command: TaskCommand) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        TaskCommand::Create(input) => {
            let id = board.create_task(NewTask {
                project_id: input.project,
                title: &input.title,
                description: &input.description,
                requirements: &input.requirements,
                acceptance: &input.acceptance,
                priority: input.priority,
                difficulty: &input.difficulty,
                profile: &input.profile,
                assignee: input.assignee.as_deref(),
                max_attempts: input.max_attempts,
                paths: &input.path,
            })?;
            emit(&json!({ "id": id }))?;
        }
        TaskCommand::List { project, limit } => emit(&board.tasks(project, limit)?)?,
        TaskCommand::Show { id } => emit(&board.task(id)?)?,
        TaskCommand::Depend {
            id,
            prerequisite,
            remove,
        } => {
            board.set_dependency(id, prerequisite, !remove)?;
            ack(id)?;
        }
        TaskCommand::Confirm { id } => {
            board.confirm(id)?;
            ack(id)?;
        }
        TaskCommand::Reject { id, reason } => {
            board.reject(id, reason.as_deref())?;
            ack(id)?;
        }
        TaskCommand::Claim {
            project,
            agent,
            lease_seconds,
        } => {
            emit(&board.claim(project, &agent, lease_seconds)?)?;
        }
        TaskCommand::Renew {
            attempt,
            lease_seconds,
        } => {
            let until = board.renew(attempt.id, attempt.attempt, &attempt.agent, lease_seconds)?;
            emit(&json!({ "id": attempt.id, "lease_until": until }))?;
        }
        TaskCommand::Submit { attempt, report } => {
            board.submit(attempt.id, attempt.attempt, &attempt.agent, &report)?;
            ack(attempt.id)?;
        }
        TaskCommand::Fail { attempt, reason } => {
            board.fail(attempt.id, attempt.attempt, &attempt.agent, &reason)?;
            ack(attempt.id)?;
        }
        TaskCommand::Review {
            id,
            attempt,
            decision,
            note,
        } => {
            let decision = match decision {
                ReviewDecision::Approve => Decision::Approve,
                ReviewDecision::Changes => Decision::RequestChanges,
            };
            board.review(id, attempt, decision, note.as_deref())?;
            ack(id)?;
        }
        TaskCommand::Transfer { task, to } => {
            board.transfer(task.id, &to, task.attempt, task.stopped)?;
            ack(task.id)?;
        }
        TaskCommand::Cancel { task, reason } => {
            board.cancel(task.id, task.attempt, task.stopped, reason.as_deref())?;
            ack(task.id)?;
        }
        TaskCommand::Recover {
            id,
            attempt,
            stopped,
        } => {
            board.recover(id, attempt, stopped)?;
            ack(id)?;
        }
        TaskCommand::History { id, after, limit } => emit(&board.history(id, after, limit)?)?,
    }
    Ok(())
}

fn data_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    base.map(|path| path.join("agentcore-team"))
}

fn ack(id: i64) -> io::Result<()> {
    emit(&json!({ "id": id }))
}

fn emit(value: &impl Serialize) -> io::Result<()> {
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, value)?;
    writeln!(output)
}
