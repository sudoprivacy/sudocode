//! Session task semantics shared by commands, tools and the runtime.
//! Storage, claim ownership and host scheduling live outside this crate.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub type Revision = Uuid;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TaskSpec {
    pub objective: String,
    pub context: String,
    pub constraints: String,
    #[serde(alias = "acceptance")]
    pub how_to_verify: String,
}

impl TaskSpec {
    pub fn overlay(&self, patch: &Self) -> Result<Self, String> {
        fn field(base: &str, proposed: &str) -> Result<String, String> {
            let value = proposed.trim();
            if value.len() > 16_384 {
                return Err("Task field exceeds 16384 bytes".into());
            }
            Ok(if value.is_empty() { base } else { value }.to_owned())
        }
        Ok(Self {
            objective: field(&self.objective, &patch.objective)?,
            context: field(&self.context, &patch.context)?,
            constraints: field(&self.constraints, &patch.constraints)?,
            how_to_verify: field(&self.how_to_verify, &patch.how_to_verify)?,
        })
    }

    #[must_use]
    pub fn document(&self, implementation: &str, legacy: bool) -> String {
        if legacy && self.objective.is_empty() {
            return format!(
                "## Context\n{}\n\n## Constraints\n{}\n\n## Acceptance Criteria\n{}\n\n{}\n",
                self.context.trim(),
                self.constraints.trim(),
                self.how_to_verify.trim(),
                implementation.trim()
            );
        }
        format!(
            "{}\n\n## Implementation\n{}\n",
            self.markdown(),
            implementation.trim()
        )
    }

    #[must_use]
    pub fn markdown(&self) -> String {
        [
            ("Objective", &self.objective),
            ("Context", &self.context),
            ("Constraints", &self.constraints),
            ("How to verify", &self.how_to_verify),
        ]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(label, value)| format!("## {label}\n{value}"))
        .collect::<Vec<_>>()
        .join("\n\n")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Active,
    Paused,
    Blocked,
    Complete,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Usage {
    pub turns: u64,
    pub tokens: u64,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Goal {
    pub id: Uuid,
    pub task_spec_ref: Uuid,
    pub status: Status,
    pub usage: Usage,
    pub reason: Option<String>,
    pub stalled_turns: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    /// Standalone reviews must never reopen or rewrite a previous goal.
    pub goal_id: Option<Uuid>,
    pub task_spec_ref: Uuid,
    pub implementation: String,
    pub legacy: bool,
    pub revision: Uuid,
    pub approval_revision: Option<Uuid>,
}

/// Revisions are immutable. Keep just the versions referenced by the current
/// goal, proposal and plan. History owns any older reviewed documents.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Tasks {
    specs: BTreeMap<Uuid, TaskSpec>,
    pub goal: Option<Goal>,
    pub plan: Option<Plan>,
    pub proposed: Option<Uuid>,
}

#[derive(Clone, Debug)]
pub enum Command {
    Get,
    Create(TaskSpec),
    Edit(TaskSpec),
    Propose(TaskSpec),
    Accept,
    Reject,
    Set(Status, Option<String>),
    Clear,
}

impl Command {
    pub fn parse(arg: &str) -> Result<Self, String> {
        let arg = arg.trim();
        let (verb, rest) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
        let spec = |v: &str| TaskSpec {
            objective: v.trim().to_string(),
            ..TaskSpec::default()
        };
        match verb {
            "" | "get" if rest.is_empty() => Ok(Self::Get),
            "create" => Ok(Self::Create(spec(rest))),
            "edit" if !rest.trim().is_empty() => Ok(Self::Edit(spec(rest))),
            "accept" if rest.is_empty() => Ok(Self::Accept),
            "reject" if rest.is_empty() => Ok(Self::Reject),
            "pause" if rest.is_empty() => Ok(Self::Set(Status::Paused, None)),
            "resume" if rest.is_empty() => Ok(Self::Set(Status::Active, None)),
            "complete" if rest.is_empty() => Ok(Self::Set(Status::Complete, None)),
            "clear" if rest.is_empty() => Ok(Self::Clear),
            "get" | "edit" | "accept" | "reject" | "pause" | "resume" | "complete" | "clear" =>
                Err("Use /goal <objective> or /goal get|edit <objective>|accept|reject|pause|resume|complete|clear".into()),
            _ => Ok(Self::Create(spec(arg))),
        }
    }

    pub fn tool(name: &str, input: &serde_json::Value) -> Result<Self, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            status: Option<Status>,
            reason: Option<String>,
            proposed: Option<TaskSpec>,
        }
        let invalid = |e: serde_json::Error| e.to_string();
        match name {
            "get_goal" => Ok(Self::Get),
            "create_goal" => Ok(Self::Create(
                serde_json::from_value(input.clone()).map_err(invalid)?,
            )),
            "update_goal" => {
                let update: Update = serde_json::from_value(input.clone()).map_err(invalid)?;
                match (update.status, update.proposed, update.reason) {
                    (None, Some(spec), None) => Ok(Self::Propose(spec)),
                    (Some(status @ (Status::Paused | Status::Complete | Status::Blocked)), None, reason) =>
                        Ok(Self::Set(status, reason)),
                    _ => Err("Supply either proposed fields for human review or a status of paused, blocked or complete".into()),
                }
            }
            _ => Err("Unknown goal operation".into()),
        }
    }
}

impl Tasks {
    #[must_use]
    pub fn spec(&self) -> Option<&TaskSpec> {
        self.specs.get(&self.goal.as_ref()?.task_spec_ref)
    }

    #[must_use]
    pub fn proposal(&self) -> Option<&TaskSpec> {
        self.specs.get(&self.proposed?)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.goal.is_some() && self.spec().is_none_or(|s| s.objective.is_empty())
            || self.proposed.is_some() && (self.proposal().is_none() || self.goal.is_none())
            || self.plan.as_ref().is_some_and(|p| {
                !self.specs.contains_key(&p.task_spec_ref)
                    || p.goal_id
                        .is_some_and(|id| self.goal.as_ref().is_none_or(|g| g.id != id))
                    || p.approval_revision.is_some_and(|id| id != p.revision)
            })
        {
            return Err("Invalid session task reference".into());
        }
        Ok(())
    }

    fn intern(&mut self, spec: TaskSpec) -> Uuid {
        if let Some((id, _)) = self.specs.iter().find(|(_, s)| **s == spec) {
            return *id;
        }
        let id = Uuid::new_v4();
        self.specs.insert(id, spec);
        id
    }

    fn prune(&mut self) {
        self.specs.retain(|id, _| {
            self.goal.as_ref().is_some_and(|g| g.task_spec_ref == *id)
                || self.plan.as_ref().is_some_and(|p| p.task_spec_ref == *id)
                || self.proposed == Some(*id)
        });
    }

    pub fn apply(&mut self, command: Command) -> Result<(), String> {
        const MISSING: &str = "No goal. Use /goal <objective> to start one.";
        match command {
            Command::Get => return Ok(()),
            Command::Create(spec) => {
                if self
                    .goal
                    .as_ref()
                    .is_some_and(|g| g.status != Status::Complete)
                {
                    return Err(
                        "A goal already exists. Use /goal edit <objective> or /goal clear.".into(),
                    );
                }
                let spec = TaskSpec::default().overlay(&spec)?;
                if spec.objective.is_empty() {
                    return Err("A goal requires an objective".into());
                }
                self.goal = Some(Goal {
                    id: Uuid::new_v4(),
                    task_spec_ref: self.intern(spec),
                    status: Status::Active,
                    usage: Usage::default(),
                    reason: None,
                    stalled_turns: 0,
                });
                self.plan = None;
                self.proposed = None;
            }
            Command::Edit(ref patch) | Command::Propose(ref patch) => {
                let current = self.spec().ok_or(MISSING)?;
                let spec = current.overlay(patch)?;
                if *current == spec {
                    return Err("The proposed task is unchanged".into());
                }
                let id = self.intern(spec);
                if matches!(command, Command::Propose(_)) {
                    self.proposed = Some(id);
                } else {
                    self.replace_spec(id)?;
                }
            }
            Command::Accept => self.replace_spec(self.proposed.ok_or("No proposed changes")?)?,
            Command::Reject => {
                self.proposed.take().ok_or("No proposed changes")?;
            }
            Command::Set(status, reason) => {
                let goal = self.goal.as_mut().ok_or(MISSING)?;
                if status == Status::Blocked
                    && reason.as_deref().is_none_or(|s| s.trim().is_empty())
                {
                    return Err("A blocked goal requires a concrete reason".into());
                }
                if status == Status::Complete && self.proposed.is_some() {
                    return Err("Resolve proposed changes before completing the goal".into());
                }
                goal.status = status;
                goal.reason = reason;
                if status == Status::Active {
                    goal.stalled_turns = 0;
                }
            }
            Command::Clear => {
                self.goal = None;
                self.proposed = None;
                self.plan = None;
            }
        }
        self.prune();
        Ok(())
    }

    fn replace_spec(&mut self, id: Uuid) -> Result<(), String> {
        let goal = self.goal.as_mut().ok_or("No goal")?;
        goal.task_spec_ref = id;
        goal.stalled_turns = 0;
        self.proposed = None;
        self.plan = None;
        Ok(())
    }

    pub fn draft(&mut self, patch: &TaskSpec, body: &str, legacy: bool) -> Result<(), String> {
        let goal_id = self.goal.as_ref().filter(|_| self.ready()).map(|g| g.id);
        let spec = self
            .spec()
            .filter(|_| goal_id.is_some())
            .cloned()
            .unwrap_or_default()
            .overlay(patch)?;
        let task_spec_ref = self.intern(spec);
        self.plan = Some(Plan {
            goal_id,
            task_spec_ref,
            implementation: body.trim().to_owned(),
            legacy,
            revision: Uuid::new_v4(),
            approval_revision: None,
        });
        self.prune();
        Ok(())
    }

    #[must_use]
    pub fn plan_spec(&self) -> Option<&TaskSpec> {
        self.specs.get(&self.plan.as_ref()?.task_spec_ref)
    }

    #[must_use]
    pub fn plan_document(&self) -> Option<String> {
        let plan = self.plan.as_ref()?;
        let spec = self.specs.get(&plan.task_spec_ref)?;
        Some(spec.document(&plan.implementation, plan.legacy))
    }

    #[must_use]
    pub fn approved_implementation(&self) -> Option<&str> {
        let goal = self.goal.as_ref()?;
        let plan = self.plan.as_ref()?;
        (plan.goal_id == Some(goal.id)
            && plan.task_spec_ref == goal.task_spec_ref
            && plan.approval_revision == Some(plan.revision))
        .then_some(plan.implementation.as_str())
    }

    pub fn approve(&mut self, revision: Uuid) -> Result<(), String> {
        let ready = self.ready();
        let plan = self
            .plan
            .as_mut()
            .filter(|p| p.revision == revision)
            .ok_or("Plan revision changed")?;
        if plan.approval_revision == Some(revision) {
            return Ok(());
        }
        if let Some(id) = plan.goal_id {
            let goal = self
                .goal
                .as_mut()
                .filter(|g| ready && g.id == id)
                .ok_or("The goal changed during review. Review the current task first.")?;
            goal.task_spec_ref = plan.task_spec_ref;
        }
        plan.approval_revision = Some(revision);
        self.prune();
        Ok(())
    }

    #[must_use]
    pub fn ready(&self) -> bool {
        self.goal
            .as_ref()
            .is_some_and(|g| g.status == Status::Active)
            && self.proposed.is_none()
    }
}
