//! Task decomposition for long-running work (Autonomy Pack). The model is the planner;
//! this module is the kernel-side plan it produces — a validated DAG of steps that the
//! runtime advances with checkpoints between steps and tiered failure retry (a per-step
//! attempt cap, the "修复次数上限"). The plan is serializable so it persists alongside the
//! session checkpoint. `TaskPlan::run` drives the plan end to end through a `StepRunner`;
//! `SessionStepRunner` runs each step as a real agent sub-task session and completes it
//! on the session's own execution evidence (never on the model's word).

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    Done,
    Failed,
    Skipped,
}

/// Objective evidence that a step actually executed work — the actions the kernel saw
/// run, mirroring the session's completion evidence. A step cannot be marked Done
/// without it, so completion is never "on the model's word".
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepEvidence {
    pub executed_actions: Vec<String>,
    pub effectful: bool,
}

impl From<&crate::agent::CompletionEvidence> for StepEvidence {
    fn from(evidence: &crate::agent::CompletionEvidence) -> Self {
        Self {
            executed_actions: evidence.executed_actions.clone(),
            effectful: evidence.effectful,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub description: String,
    pub status: StepStatus,
    pub attempts: u32,
    pub max_attempts: u32,
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub evidence: Option<StepEvidence>,
}

impl PlanStep {
    pub fn new(
        id: impl Into<String>,
        description: impl Into<String>,
        max_attempts: u32,
        depends_on: Vec<String>,
    ) -> Self {
        Self {
            id: id.into(),
            description: description.into(),
            status: StepStatus::Pending,
            attempts: 0,
            max_attempts: max_attempts.max(1),
            depends_on,
            evidence: None,
        }
    }
}

/// The result of failing a step: either it will be retried, or its attempt budget is
/// exhausted and the step is now Failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepProgress {
    Retrying { attempt: u32, max: u32 },
    Exhausted,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DecompositionError {
    #[error("plan has no steps")]
    Empty,
    #[error("duplicate step id {0:?}")]
    DuplicateStep(String),
    #[error("step {step:?} depends on unknown step {dependency:?}")]
    UnknownDependency { step: String, dependency: String },
    #[error("plan has a dependency cycle")]
    DependencyCycle,
    #[error("no step with id {0:?}")]
    UnknownStep(String),
    #[error("step {0:?} cannot be completed without execution evidence")]
    UnverifiedCompletion(String),
}

/// A validated, ordered plan of steps decomposed from one task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskPlan {
    pub task: String,
    pub steps: Vec<PlanStep>,
}

impl TaskPlan {
    /// Build and validate a plan: non-empty, unique ids, dependencies that exist, and an
    /// acyclic dependency graph.
    pub fn new(task: impl Into<String>, steps: Vec<PlanStep>) -> Result<Self, DecompositionError> {
        if steps.is_empty() {
            return Err(DecompositionError::Empty);
        }
        let mut ids = std::collections::HashSet::new();
        for step in &steps {
            if !ids.insert(step.id.clone()) {
                return Err(DecompositionError::DuplicateStep(step.id.clone()));
            }
        }
        for step in &steps {
            for dependency in &step.depends_on {
                if !ids.contains(dependency) {
                    return Err(DecompositionError::UnknownDependency {
                        step: step.id.clone(),
                        dependency: dependency.clone(),
                    });
                }
            }
        }
        if has_cycle(&steps) {
            return Err(DecompositionError::DependencyCycle);
        }
        Ok(Self {
            task: task.into(),
            steps,
        })
    }

    fn step(&self, id: &str) -> Option<&PlanStep> {
        self.steps.iter().find(|s| s.id == id)
    }

    fn step_mut(&mut self, id: &str) -> Result<&mut PlanStep, DecompositionError> {
        self.steps
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| DecompositionError::UnknownStep(id.to_owned()))
    }

    /// The next step ready to run: the first Pending step whose dependencies are all Done
    /// (or Skipped). Returns its id, or `None` when nothing is runnable right now.
    pub fn next_runnable(&self) -> Option<String> {
        self.steps
            .iter()
            .find(|step| {
                step.status == StepStatus::Pending
                    && step.depends_on.iter().all(|dep| {
                        matches!(
                            self.step(dep).map(|s| s.status),
                            Some(StepStatus::Done) | Some(StepStatus::Skipped)
                        )
                    })
            })
            .map(|step| step.id.clone())
    }

    /// Mark a step Running and count the attempt.
    pub fn start(&mut self, id: &str) -> Result<(), DecompositionError> {
        let step = self.step_mut(id)?;
        step.status = StepStatus::Running;
        step.attempts += 1;
        Ok(())
    }

    /// Mark a step Done, backed by objective execution evidence. A step that executed
    /// nothing observable cannot be completed on the model's word alone.
    pub fn complete(&mut self, id: &str, evidence: StepEvidence) -> Result<(), DecompositionError> {
        if evidence.executed_actions.is_empty() {
            return Err(DecompositionError::UnverifiedCompletion(id.to_owned()));
        }
        let step = self.step_mut(id)?;
        step.status = StepStatus::Done;
        step.evidence = Some(evidence);
        Ok(())
    }

    /// Fail a step: retry if its attempt budget remains, otherwise mark it Failed.
    pub fn fail(&mut self, id: &str) -> Result<StepProgress, DecompositionError> {
        let step = self.step_mut(id)?;
        if step.attempts < step.max_attempts {
            step.status = StepStatus::Pending;
            Ok(StepProgress::Retrying {
                attempt: step.attempts,
                max: step.max_attempts,
            })
        } else {
            step.status = StepStatus::Failed;
            Ok(StepProgress::Exhausted)
        }
    }

    /// Every step is Done or Skipped.
    pub fn is_complete(&self) -> bool {
        self.steps
            .iter()
            .all(|s| matches!(s.status, StepStatus::Done | StepStatus::Skipped))
    }

    /// Any step has exhausted its retries.
    pub fn is_failed(&self) -> bool {
        self.steps.iter().any(|s| s.status == StepStatus::Failed)
    }

    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(self)
    }
    pub fn from_json(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str(json)
    }

    /// Drive the plan to a terminal state: run each runnable step through `runner`,
    /// advancing on evidence-backed completion, retrying (tiered) on failure or
    /// unverified completion, and pausing the whole plan when a step needs approval.
    pub async fn run<R: StepRunner>(
        &mut self,
        runner: &mut R,
    ) -> Result<PlanResult, DecompositionError> {
        self.run_checkpointed(runner, &mut |_| {}).await
    }

    /// Like `run`, but persists the plan via `checkpoint` after every step transition,
    /// so a crash leaves a durable record. On restart, deserialize the plan and call
    /// `run` again — already-Done steps are skipped (`next_runnable` returns only Pending
    /// steps), so the plan resumes where it stopped without repeating completed steps.
    /// Combined with the session's executed-call anti-replay, side effects inside a step
    /// are not replayed either.
    pub async fn run_checkpointed<R, C>(
        &mut self,
        runner: &mut R,
        checkpoint: &mut C,
    ) -> Result<PlanResult, DecompositionError>
    where
        R: StepRunner,
        C: FnMut(&TaskPlan),
    {
        while let Some(id) = self.next_runnable() {
            self.start(&id)?;
            let step = self.step(&id).cloned().expect("a runnable step exists");
            match runner.run(&step).await {
                StepOutcome::Completed { evidence } if !evidence.executed_actions.is_empty() => {
                    self.complete(&id, evidence)?;
                }
                // A failure, or a completion with no objective evidence, is a step
                // failure: retry while the attempt budget remains, else fail the plan.
                StepOutcome::Completed { .. } | StepOutcome::Failed { .. } => {
                    if matches!(self.fail(&id)?, StepProgress::Exhausted) {
                        checkpoint(self);
                        return Ok(PlanResult::Failed { step: id });
                    }
                }
                StepOutcome::Paused => {
                    checkpoint(self);
                    return Ok(PlanResult::Paused { step: id });
                }
            }
            checkpoint(self);
        }
        checkpoint(self);
        Ok(PlanResult::Completed)
    }
}

/// The result of running one plan step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    Completed { evidence: StepEvidence },
    Failed { reason: String },
    Paused,
}

/// The terminal state of a plan run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanResult {
    Completed,
    Failed { step: String },
    Paused { step: String },
}

/// Runs a single plan step (typically as one sub-task session).
pub trait StepRunner {
    fn run(&mut self, step: &PlanStep) -> impl std::future::Future<Output = StepOutcome> + Send;
}

/// A `StepRunner` that runs each step as a fresh agent sub-task session built by a
/// factory. The step's completion evidence comes from the session's own audit.
pub struct SessionStepRunner<F> {
    make_session: F,
}

impl<F> SessionStepRunner<F> {
    pub fn new(make_session: F) -> Self {
        Self { make_session }
    }
}

impl<F, M, E> StepRunner for SessionStepRunner<F>
where
    F: FnMut(&str) -> crate::agent::AgentSession<M, E> + Send,
    M: crate::model::Model + Send,
    E: crate::dispatch::ToolExecutor + Send + Sync,
{
    fn run(&mut self, step: &PlanStep) -> impl std::future::Future<Output = StepOutcome> + Send {
        let task = step.description.clone();
        let mut session = (self.make_session)(&task);
        async move {
            match session.start(&task).await {
                Ok(outcome) => match &outcome {
                    crate::agent::AgentOutcome::Responded { .. } => StepOutcome::Completed {
                        evidence: StepEvidence::from(&outcome.completion_evidence()),
                    },
                    crate::agent::AgentOutcome::AwaitingApproval { .. }
                    | crate::agent::AgentOutcome::PlanProposed { .. } => StepOutcome::Paused,
                    crate::agent::AgentOutcome::Failed { reason, .. } => StepOutcome::Failed {
                        reason: reason.clone(),
                    },
                },
                Err(error) => StepOutcome::Failed {
                    reason: error.to_string(),
                },
            }
        }
    }
}

/// Kahn's algorithm: returns true if the dependency graph has a cycle.
fn has_cycle(steps: &[PlanStep]) -> bool {
    use std::collections::HashMap;
    let mut indegree: HashMap<&str, usize> = steps.iter().map(|s| (s.id.as_str(), 0)).collect();
    for step in steps {
        for _dep in &step.depends_on {
            *indegree.get_mut(step.id.as_str()).unwrap() += 1;
        }
    }
    let mut queue: Vec<&str> = indegree
        .iter()
        .filter_map(|(id, deg)| if *deg == 0 { Some(*id) } else { None })
        .collect();
    let mut removed = 0;
    while let Some(id) = queue.pop() {
        removed += 1;
        for step in steps {
            if step.depends_on.iter().any(|d| d == id) {
                let entry = indegree.get_mut(step.id.as_str()).unwrap();
                *entry -= 1;
                if *entry == 0 {
                    queue.push(step.id.as_str());
                }
            }
        }
    }
    removed != steps.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> TaskPlan {
        TaskPlan::new(
            "refactor module",
            vec![
                PlanStep::new("locate", "find the code", 2, vec![]),
                PlanStep::new("edit", "apply the change", 2, vec!["locate".into()]),
                PlanStep::new("verify", "run tests", 3, vec!["edit".into()]),
            ],
        )
        .unwrap()
    }

    fn evidence() -> StepEvidence {
        StepEvidence {
            executed_actions: vec!["fs.read".into()],
            effectful: false,
        }
    }

    #[test]
    fn next_runnable_respects_dependencies() {
        let mut p = plan();
        assert_eq!(p.next_runnable().as_deref(), Some("locate"));
        p.start("locate").unwrap();
        // edit not runnable until locate is done
        assert_eq!(p.next_runnable(), None);
        p.complete("locate", evidence()).unwrap();
        assert_eq!(p.next_runnable().as_deref(), Some("edit"));
    }

    #[test]
    fn completing_steps_advances_to_completion() {
        let mut p = plan();
        for id in ["locate", "edit", "verify"] {
            assert_eq!(p.next_runnable().as_deref(), Some(id));
            p.start(id).unwrap();
            p.complete(id, evidence()).unwrap();
        }
        assert!(p.is_complete());
        assert!(!p.is_failed());
        assert_eq!(p.next_runnable(), None);
    }

    #[test]
    fn completing_without_evidence_is_unverified() {
        let mut p = plan();
        p.start("locate").unwrap();
        assert_eq!(
            p.complete("locate", StepEvidence::default()),
            Err(DecompositionError::UnverifiedCompletion("locate".into()))
        );
        // rejected -> the step is not marked Done
        assert_eq!(p.steps[0].status, StepStatus::Running);
        assert!(!p.is_complete());
    }

    #[test]
    fn tiered_retry_then_exhaustion() {
        let mut p = plan(); // "edit" has max_attempts 2
        p.complete("locate", evidence()).unwrap();
        p.start("edit").unwrap();
        assert_eq!(
            p.fail("edit").unwrap(),
            StepProgress::Retrying { attempt: 1, max: 2 }
        );
        // retryable -> pending again
        assert_eq!(p.next_runnable().as_deref(), Some("edit"));
        p.start("edit").unwrap();
        assert_eq!(p.fail("edit").unwrap(), StepProgress::Exhausted);
        assert!(p.is_failed());
        assert_eq!(p.next_runnable(), None);
    }

    #[test]
    fn duplicate_unknown_dep_and_cycle_are_rejected() {
        assert_eq!(
            TaskPlan::new(
                "t",
                vec![
                    PlanStep::new("a", "", 1, vec![]),
                    PlanStep::new("a", "", 1, vec![]),
                ],
            ),
            Err(DecompositionError::DuplicateStep("a".into()))
        );
        assert_eq!(
            TaskPlan::new("t", vec![PlanStep::new("a", "", 1, vec!["ghost".into()])]),
            Err(DecompositionError::UnknownDependency {
                step: "a".into(),
                dependency: "ghost".into()
            })
        );
        assert_eq!(
            TaskPlan::new(
                "t",
                vec![
                    PlanStep::new("a", "", 1, vec!["b".into()]),
                    PlanStep::new("b", "", 1, vec!["a".into()]),
                ],
            ),
            Err(DecompositionError::DependencyCycle)
        );
        assert_eq!(
            TaskPlan::new("t", Vec::new()),
            Err(DecompositionError::Empty)
        );
    }

    /// A scripted runner that replays a fixed queue of step outcomes.
    struct QueueRunner {
        outcomes: std::collections::VecDeque<StepOutcome>,
    }
    impl StepRunner for QueueRunner {
        fn run(
            &mut self,
            _step: &PlanStep,
        ) -> impl std::future::Future<Output = StepOutcome> + Send {
            let out = self.outcomes.pop_front().unwrap_or(StepOutcome::Failed {
                reason: "no scripted outcome".into(),
            });
            std::future::ready(out)
        }
    }

    #[tokio::test]
    async fn run_drives_a_plan_to_completion() {
        let mut p = plan();
        let mut runner = QueueRunner {
            outcomes: vec![
                StepOutcome::Completed {
                    evidence: evidence(),
                },
                StepOutcome::Completed {
                    evidence: evidence(),
                },
                StepOutcome::Completed {
                    evidence: evidence(),
                },
            ]
            .into(),
        };
        assert_eq!(p.run(&mut runner).await.unwrap(), PlanResult::Completed);
        assert!(p.is_complete());
    }

    #[tokio::test]
    async fn run_retries_then_fails_the_plan() {
        let mut p = TaskPlan::new("t", vec![PlanStep::new("s", "do", 2, vec![])]).unwrap();
        let mut runner = QueueRunner {
            outcomes: vec![
                StepOutcome::Failed {
                    reason: "boom".into(),
                },
                StepOutcome::Failed {
                    reason: "boom".into(),
                },
            ]
            .into(),
        };
        assert_eq!(
            p.run(&mut runner).await.unwrap(),
            PlanResult::Failed { step: "s".into() }
        );
        assert!(p.is_failed());
    }

    #[tokio::test]
    async fn run_treats_unverified_completion_as_failure() {
        let mut p = TaskPlan::new("t", vec![PlanStep::new("s", "do", 2, vec![])]).unwrap();
        let mut runner = QueueRunner {
            outcomes: vec![
                StepOutcome::Completed {
                    evidence: StepEvidence::default(),
                },
                StepOutcome::Completed {
                    evidence: StepEvidence::default(),
                },
            ]
            .into(),
        };
        // empty-evidence completion -> retried -> exhausted -> plan fails
        assert_eq!(
            p.run(&mut runner).await.unwrap(),
            PlanResult::Failed { step: "s".into() }
        );
    }

    /// A runner that records which step ids it was asked to run; always completes with
    /// evidence.
    #[derive(Default)]
    struct RecordingRunner {
        ran: Vec<String>,
    }
    impl StepRunner for RecordingRunner {
        fn run(
            &mut self,
            step: &PlanStep,
        ) -> impl std::future::Future<Output = StepOutcome> + Send {
            self.ran.push(step.id.clone());
            std::future::ready(StepOutcome::Completed {
                evidence: evidence(),
            })
        }
    }

    #[tokio::test]
    async fn checkpointed_run_resumes_without_repeating_completed_steps() {
        let mut p = TaskPlan::new(
            "t",
            vec![
                PlanStep::new("a", "first", 1, vec![]),
                PlanStep::new("b", "second", 1, vec!["a".into()]),
            ],
        )
        .unwrap();

        // First run: capture a checkpoint snapshot after every step transition.
        let mut snapshots: Vec<String> = Vec::new();
        let mut runner1 = RecordingRunner::default();
        p.run_checkpointed(&mut runner1, &mut |plan| {
            snapshots.push(plan.to_json().unwrap())
        })
        .await
        .unwrap();
        assert_eq!(runner1.ran, vec!["a".to_string(), "b".to_string()]);

        // The first snapshot is the state after step "a" resolved: a Done, b Pending.
        let after_a = TaskPlan::from_json(&snapshots[0]).unwrap();
        assert_eq!(after_a.steps[0].status, StepStatus::Done);
        assert_eq!(after_a.steps[1].status, StepStatus::Pending);

        // "Restart" from that snapshot and run again: only "b" should run.
        let mut restored = after_a;
        let mut runner2 = RecordingRunner::default();
        restored.run(&mut runner2).await.unwrap();
        assert_eq!(runner2.ran, vec!["b".to_string()]);
        assert!(restored.is_complete());
    }

    #[tokio::test]
    async fn run_pauses_the_plan_when_a_step_needs_approval() {
        let mut p = plan();
        let mut runner = QueueRunner {
            outcomes: vec![StepOutcome::Paused].into(),
        };
        assert_eq!(
            p.run(&mut runner).await.unwrap(),
            PlanResult::Paused {
                step: "locate".into()
            }
        );
        assert!(!p.is_complete());
    }

    #[test]
    fn plan_round_trips_through_json() {
        let mut p = plan();
        p.start("locate").unwrap();
        p.complete("locate", evidence()).unwrap();
        let restored = TaskPlan::from_json(&p.to_json().unwrap()).unwrap();
        assert_eq!(restored, p);
    }
}
