mod board;
pub mod plan;

pub use board::{Board, GptRun};
use serde::Serialize;
use std::fmt;

#[derive(Debug)]
pub enum Error {
    Sql(rusqlite::Error),
    Invalid(&'static str),
    Conflict(&'static str),
    NotFound(&'static str, i64),
    UnsupportedSchema(i64),
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(error) => write!(out, "SQLite: {error}"),
            Self::Invalid(message) | Self::Conflict(message) => out.write_str(message),
            Self::NotFound(entity, id) => write!(out, "{entity} {id} not found"),
            Self::UnsupportedSchema(version) => {
                write!(out, "unsupported database schema {version}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sql(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Serialize)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub created_at: i64,
}

pub struct NewTask<'a> {
    pub project_id: i64,
    pub title: &'a str,
    pub description: &'a str,
    pub requirements: &'a str,
    pub acceptance: &'a str,
    pub priority: i32,
    pub difficulty: &'a str,
    pub profile: &'a str,
    pub assignee: Option<&'a str>,
    pub max_attempts: u8,
    pub paths: &'a [String],
}

#[derive(Debug, Serialize)]
pub struct Task {
    pub id: i64,
    pub project_id: i64,
    pub title: String,
    pub description: String,
    pub requirements: String,
    pub acceptance: String,
    pub priority: i32,
    pub difficulty: String,
    pub profile: String,
    pub assignee: Option<String>,
    pub status: String,
    pub blocked_reason: Option<String>,
    pub generation: i64,
    pub max_attempts: u8,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct TaskDetails {
    #[serde(flatten)]
    pub task: Task,
    pub dependencies: Vec<i64>,
    pub paths: Vec<String>,
    pub latest_attempt: Option<Attempt>,
}

#[derive(Debug, Serialize)]
pub struct Attempt {
    pub task_id: i64,
    pub generation: i64,
    pub owner: String,
    pub started_at: i64,
    pub lease_until: i64,
    pub ended_at: Option<i64>,
    pub outcome: String,
    pub result: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Event {
    pub id: i64,
    pub task_id: i64,
    pub generation: Option<i64>,
    pub kind: String,
    pub detail: Option<String>,
    pub created_at: i64,
}

#[derive(Clone, Copy)]
pub enum Decision {
    Approve,
    RequestChanges,
}
