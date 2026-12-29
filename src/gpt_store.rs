use super::*;
use crate::plan::Plan;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Serialize)]
pub struct GptRun {
    pub id: i64,
    pub project_id: i64,
    pub model: String,
    pub kind: String,
    pub status: String,
    pub thread_id: Option<String>,
    pub result: Option<String>,
    pub metrics: Option<Value>,
    pub cancel_requested: bool,
    pub source_id: Option<i64>,
    pub imported_ids: Option<Vec<i64>>,
}

impl Board {
    pub fn gpt_run(&self, id: i64) -> Result<GptRun> {
        fetch(&self.db, id)
    }

    pub fn gpt_start(
        &mut self,
        project: i64,
        model: &str,
        kind: &str,
        source: Option<i64>,
    ) -> Result<i64> {
        self.write(|tx| {
            require_project(tx, project)?;
            let thread = if let Some(id) = source {
                let run = fetch(tx, id)?;
                if run.project_id != project
                    || run.model != model
                    || run.kind != kind
                    || run.status != "completed"
                {
                    return Err(Error::Conflict(
                        "source run must be completed with the same project, model and kind",
                    ));
                }
                Some(
                    run.thread_id
                        .ok_or(Error::Conflict("missing saved Codex session"))?,
                )
            } else {
                None
            };
            if let Some(thread) = &thread {
                let running: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM gpt_runs WHERE thread_id=?1 AND status='running')",
                    [thread],
                    |row| row.get(0),
                )?;
                if running {
                    return Err(Error::Conflict("Codex session already in use"));
                }
            }
            Ok(tx.query_row(
                "INSERT INTO gpt_runs(project_id,model,kind,source_id,thread_id)
                VALUES (?1,?2,?3,?4,?5) RETURNING id",
                params![project, model, kind, source, thread],
                |row| row.get(0),
            )?)
        })
    }

    pub fn gpt_thread(&mut self, id: i64, thread: &str) -> Result<()> {
        self.write(|tx| {
            let changed = tx.execute(
                "UPDATE gpt_runs SET thread_id=?2 WHERE id=?1 AND status='running'
                AND (thread_id IS NULL OR thread_id=?2)",
                params![id, thread],
            )?;
            if changed == 1 {
                Ok(())
            } else {
                Err(Error::Conflict("Codex thread changed or run ended"))
            }
        })
    }

    pub fn gpt_cancel(&mut self, id: i64) -> Result<()> {
        self.write(|tx| {
            if tx.execute(
                "UPDATE gpt_runs SET cancel_requested=1 WHERE id=?1 AND status='running'",
                [id],
            )? == 1
            {
                Ok(())
            } else {
                Err(Error::Conflict("Codex run is not active"))
            }
        })
    }

    pub fn gpt_cancel_requested(&self, id: i64) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT cancel_requested FROM gpt_runs WHERE id=?1",
            [id],
            |r| r.get(0),
        )?)
    }

    pub fn gpt_finish(
        &mut self,
        id: i64,
        status: &str,
        result: Option<&str>,
        metrics: &Value,
    ) -> Result<GptRun> {
        self.write(|tx| {
            let changed = tx.execute("UPDATE gpt_runs SET
                status=CASE WHEN cancel_requested=1 AND ?2<>'stop_unconfirmed' THEN 'cancelled' ELSE ?2 END,
                result=CASE WHEN cancel_requested=0 AND ?2='completed' THEN ?3 END,
                metrics=?4, finished_at=unixepoch() WHERE id=?1 AND status='running'",
                params![id,status,result,metrics.to_string()])?;
            if changed != 1 { return Err(Error::Conflict("Codex run already finalized")); }
            fetch(tx, id)
        })
    }

    pub fn gpt_import(&mut self, id: i64) -> Result<Vec<i64>> {
        self.write(|tx| {
            let run = fetch(tx, id)?;
            if let Some(ids) = run.imported_ids { return Ok(ids); }
            if run.kind != "plan" || run.status != "completed" {
                return Err(Error::Conflict("only a completed plan can be imported"));
            }
            let plan = Plan::parse(run.result.as_deref().ok_or(Error::Invalid("plan missing"))?)?;
            let mut lookup = BTreeMap::new();
            let mut ids = Vec::new();
            for task in &plan.tasks {
                let task_id = insert_task(tx, NewTask {
                    project_id:run.project_id, title:&task.title, description:&task.description,
                    requirements:"", acceptance:&task.acceptance.join("\n"), priority:0,
                    difficulty:&task.difficulty, profile:"developer", assignee:None, max_attempts:3, paths:&task.paths,
                })?;
                lookup.insert(task.key.as_str(), task_id);
                ids.push(task_id);
                record(tx, run.project_id, task_id, None, "gpt_plan_imported", Some(&id.to_string()))?;
            }
            for task in &plan.tasks {
                for dependency in &task.depends_on {
                    tx.execute("INSERT INTO dependencies(project_id,task_id,prerequisite_id) VALUES (?1,?2,?3)",
                        params![run.project_id,lookup[task.key.as_str()],lookup[dependency.as_str()]])?;
                }
            }
            tx.execute("UPDATE gpt_runs SET imported_ids=?2 WHERE id=?1",
                params![id, serde_json::json!(ids).to_string()])?;
            Ok(ids)
        })
    }
}

fn fetch(db: &Connection, id: i64) -> Result<GptRun> {
    let (mut run, metrics, ids) = db
        .query_row(
            "SELECT id,project_id,model,kind,status,thread_id,result,
        metrics,cancel_requested,source_id,imported_ids FROM gpt_runs WHERE id=?1",
            [id],
            |r| {
                Ok((
                    GptRun {
                        id: r.get(0)?,
                        project_id: r.get(1)?,
                        model: r.get(2)?,
                        kind: r.get(3)?,
                        status: r.get(4)?,
                        thread_id: r.get(5)?,
                        result: r.get(6)?,
                        metrics: None,
                        cancel_requested: r.get(8)?,
                        source_id: r.get(9)?,
                        imported_ids: None,
                    },
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(10)?,
                ))
            },
        )
        .optional()?
        .ok_or(Error::NotFound("Codex run", id))?;
    run.metrics = metrics
        .map(|v| serde_json::from_str(&v))
        .transpose()
        .map_err(|_| Error::Invalid("invalid stored metrics"))?;
    run.imported_ids = ids
        .map(|v| serde_json::from_str(&v))
        .transpose()
        .map_err(|_| Error::Invalid("invalid stored task IDs"))?;
    Ok(run)
}
