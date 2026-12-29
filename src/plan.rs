use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub tasks: Vec<PlanTask>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanTask {
    pub key: String,
    pub title: String,
    pub description: String,
    pub difficulty: String,
    pub paths: Vec<String>,
    pub acceptance: Vec<String>,
    pub depends_on: Vec<String>,
}

impl Plan {
    pub fn parse(json: &str) -> Result<Self> {
        if json.len() > 128 * 1024 {
            return Err(Error::Invalid("plan exceeds 128 KiB"));
        }
        let plan: Self =
            serde_json::from_str(json).map_err(|_| Error::Invalid("invalid plan JSON"))?;
        plan.validate()?;
        Ok(plan)
    }

    fn validate(&self) -> Result<()> {
        if !(1..=64).contains(&self.tasks.len()) {
            return Err(Error::Invalid("plan must contain 1 to 64 tasks"));
        }
        let mut keys = BTreeMap::new();
        for (index, task) in self.tasks.iter().enumerate() {
            if task.key.is_empty()
                || task.key.len() > 48
                || !task
                    .key
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                || keys.insert(task.key.as_str(), index).is_some()
            {
                return Err(Error::Invalid("invalid or duplicate task key"));
            }
            if !valid_text(&task.title, 256)
                || !valid_text(&task.description, 4096)
                || !matches!(
                    task.difficulty.as_str(),
                    "easy" | "medium" | "hard" | "critical"
                )
                || !(1..=16).contains(&task.acceptance.len())
                || task.acceptance.iter().any(|text| !valid_text(text, 1024))
                || task.paths.len() > 32
                || task.paths.iter().any(|path| !valid_path(path))
            {
                return Err(Error::Invalid(
                    "invalid task text, difficulty, criteria or paths",
                ));
            }
        }
        let mut degree = vec![0; self.tasks.len()];
        let mut followers = vec![Vec::new(); self.tasks.len()];
        for (index, task) in self.tasks.iter().enumerate() {
            let mut seen = BTreeSet::new();
            for key in &task.depends_on {
                let dependency = *keys
                    .get(key.as_str())
                    .ok_or(Error::Invalid("unknown task dependency"))?;
                if index == dependency || !seen.insert(dependency) {
                    return Err(Error::Invalid("self or duplicate dependency"));
                }
                followers[dependency].push(index);
                degree[index] += 1;
            }
        }
        let mut queue: VecDeque<_> = (0..degree.len()).filter(|&i| degree[i] == 0).collect();
        let mut visited = 0;
        while let Some(index) = queue.pop_front() {
            visited += 1;
            for &follower in &followers[index] {
                degree[follower] -= 1;
                if degree[follower] == 0 {
                    queue.push_back(follower);
                }
            }
        }
        if visited != degree.len() {
            return Err(Error::Invalid("plan contains a dependency cycle"));
        }
        Ok(())
    }
}

fn valid_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.len() <= max && !text.contains('\0')
}

fn valid_path(path: &str) -> bool {
    path.len() <= 240
        && !path.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|segment| {
            if segment.is_empty() || segment.trim() != segment || segment.ends_with('.') {
                return false;
            }
            let device = segment.split('.').next().unwrap_or("").to_ascii_uppercase();
            !matches!(
                device.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            ) && !(["COM", "LPT"].iter().any(|prefix| {
                device.strip_prefix(prefix).is_some_and(|tail| {
                    matches!(
                        tail,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
            }))
        })
}
