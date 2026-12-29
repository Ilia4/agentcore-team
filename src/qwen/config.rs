use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs, io,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub opencode: PathBuf,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
}

pub(super) const MODEL: &str = "qwen4-35b";
pub(super) const CLIENT_MODEL: &str = "tandem-local/qwen4-35b";
pub(super) const AGENT: &str = "agentcore";

fn default_port() -> u16 {
    8080
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Limits {
    pub ready_seconds: u64,
    pub first_progress_seconds: u64,
    pub stall_seconds: u64,
    pub total_seconds: u64,
    pub drain_seconds: u64,
    pub min_prefill_tokens_per_second: u64,
    pub repeated_errors: usize,
    pub requests: usize,
    pub event_bytes: usize,
    pub report_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            ready_seconds: 180,
            first_progress_seconds: 240,
            stall_seconds: 120,
            total_seconds: 1800,
            drain_seconds: 180,
            min_prefill_tokens_per_second: 4,
            repeated_errors: 3,
            requests: 12,
            event_bytes: 128 * 1024,
            report_bytes: 128 * 1024,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    pub system: String,
    pub tools: Vec<String>,
}

impl Config {
    pub(super) fn load(path: &Path) -> io::Result<Self> {
        let file = fs::File::open(path)?;
        if file.metadata()?.len() > 256 * 1024 {
            return Err(bad("Qwen config exceeds 256 KiB"));
        }
        let config: Self = serde_json::from_reader(file).map_err(io::Error::other)?;
        let limits = &config.limits;
        if !config.opencode.is_absolute()
            || !config.opencode.is_file()
            || !config
                .opencode
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return Err(bad(
                "configure an absolute path to the standalone OpenCode .exe",
            ));
        }
        if config.port == 0
            || ![
                limits.ready_seconds,
                limits.first_progress_seconds,
                limits.stall_seconds,
                limits.total_seconds,
                limits.drain_seconds,
            ]
            .iter()
            .all(|v| (1..=10_800).contains(v))
            || !(1..=1_000_000).contains(&limits.min_prefill_tokens_per_second)
            || !(1..=32).contains(&limits.repeated_errors)
            || !(1..=32).contains(&limits.requests)
            || !(1024..=1024 * 1024).contains(&limits.event_bytes)
            || !(1024..=1024 * 1024).contains(&limits.report_bytes)
        {
            return Err(bad("Qwen limits are outside their supported range"));
        }
        for name in config.profiles.keys() {
            config.profile(name)?;
        }
        Ok(config)
    }

    pub(super) fn endpoint(&self) -> SocketAddr {
        (Ipv4Addr::LOCALHOST, self.port).into()
    }

    pub(super) fn profile(&self, name: &str) -> io::Result<Profile> {
        let (system, allowed, defaults): (&str, &[&str], &[&str]) = match name {
            "analyzer" => (
                "Analyze the supplied text and report concrete requirements. Reply in plain text.",
                &["read"],
                &[],
            ),
            "planner" => (
                "Propose a short plan using the supplied requirements and acceptance criteria.",
                &["read"],
                &[],
            ),
            "developer" => (
                "Inspect the supplied task and report the implementation approach. Work within the assigned workspace.",
                &["read", "glob", "grep"],
                &["read", "glob", "grep"],
            ),
            "reviewer" => (
                "Review the supplied evidence against the acceptance criteria. Report concrete findings.",
                &["read", "grep"],
                &["read"],
            ),
            "tester" => (
                "Analyze testing evidence and report reproducible test cases.",
                &["read", "glob"],
                &["read"],
            ),
            "fixer" => (
                "Analyze the reported failure and identify the smallest correction.",
                &["read", "grep"],
                &["read", "grep"],
            ),
            _ => return Err(bad("unknown Qwen profile")),
        };
        let profile = self.profiles.get(name).cloned().unwrap_or(Profile {
            system: system.into(),
            tools: defaults.iter().map(|name| (*name).into()).collect(),
        });
        if profile.system.trim().is_empty()
            || profile.system.len() > 8192
            || profile
                .tools
                .iter()
                .any(|tool| !allowed.contains(&tool.as_str()))
        {
            return Err(bad("profile contains an unsupported tool or system prompt"));
        }
        Ok(profile)
    }
}

impl Profile {
    pub(super) fn document(&self, address: SocketAddr, key: &str) -> Value {
        let mut permissions = vec![json!({"action":"*", "resource":"*", "effect":"deny"})];
        permissions.extend(
            self.tools
                .iter()
                .map(|tool| json!({"action":tool, "resource":"*", "effect":"allow"})),
        );
        permissions.push(json!({"action":"external_directory", "resource":"*", "effect":"deny"}));
        json!({
            "model": CLIENT_MODEL,
            "providers": {"tandem-local": {
                "name": "RustingStrata via AgentCore Team",
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {"baseURL": format!("http://{address}/v1"), "apiKey": key},
                "models": {"qwen4-35b": {"name": "Qwen 35B", "limit": {"context":126976, "output":32768},
                    "capabilities":{"tools": true, "input":["text"], "output":["text"]}}}
            }},
            "agents": {"agentcore": {"mode":"primary", "description":"AgentCore Team task",
                "system":self.system, "permissions":permissions}},
            "permissions":[{"action":"external_directory","resource":"*","effect":"deny"}]
        })
    }
}

fn bad(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
