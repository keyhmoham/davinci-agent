//! The decision-first task pipeline.
//!
//! extract → retrieve → route → (direct binding | skill match) → select mode →
//! plan → execute → verify → answer → learn.
//!
//! Every stage prefers the cheapest component that can do the job: code, then
//! the decision model, then the worker model, then (only when needed) a planner model.

use crate::engine::{ContextBase, Inner, TaskCtx};
use crate::{answer, planner, prompts, session, skills};
use chrono::Utc;
use dfae_core::*;
use dfae_decision::Decided;
use dfae_memory::{ContextInput, build_context, dedupe_memories, rank_memories};
use dfae_models::Tier;
use dfae_tools::{DirectCall, bind_direct};
use futures_util::FutureExt;
use serde_json::{Value, json};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

pub(crate) struct SkillMatch {
    pub memory_id: String,
    pub similarity: f32,
    pub plan: Plan,
}

impl Inner {
    pub(crate) async fn run_task(self: Arc<Self>, ctx: Arc<TaskCtx>) {
        // Top-level tasks pass through admission control (agents are limited by
        // their worker pools instead). A queued task stays `created`.
        let mut admitted = true;
        let _admission = if ctx.depth == 0 {
            match self.dispatcher.try_admit() {
                Some(p) => Some(p),
                None => {
                    let position = self.dispatcher.snapshot().queued + 1;
                    self.emit(&ctx, EventKind::Queued { position }).await;
                    tokio::select! {
                        _ = ctx.cancel.cancelled() => {
                            admitted = false;
                            None
                        }
                        (p, _) = self.dispatcher.admit() => Some(p),
                    }
                }
            }
        } else {
            None
        };
        let outcome = if !admitted {
            Err("cancelled".to_string())
        } else {
            match AssertUnwindSafe(self.pipeline(&ctx)).catch_unwind().await {
                Ok(r) => r,
                Err(_) => Err("internal error: the task pipeline panicked".to_string()),
            }
        };
        self.finalize(&ctx, outcome).await;
        // a directory server that refused this task's calls for want of a login is forgotten now, not by the next task's search
        if !ctx.mcp.lock().is_empty()
            && let Some(hub) = self.mcp.get().cloned()
        {
            hub.forget_locked().await;
        }
        self.live.lock().remove(&ctx.id);
        ctx.permit.lock().take(); // free the worker slot before the coordinator wakes
        let done = ctx.done.lock().take();
        if let Some(tx) = done {
            let rec = ctx.rec.lock().await.clone();
            let _ = tx.send(rec);
        }
    }

    pub(crate) fn decision_state(&self, goal: &str, entities: &[Entity]) -> DecisionState {
        DecisionState {
            request: goal.to_string(),
            entities: entities.iter().filter(|e| e.label != "action").take(12).map(|e| EntityBrief { label: e.label.clone(), text: e.text.clone() }).collect(),
            ..Default::default()
        }
    }

    async fn pipeline(self: &Arc<Self>, ctx: &Arc<TaskCtx>) -> Result<(), String> {
        self.set_status(ctx, TaskStatus::Running).await;
        let (goal, req) = {
            let r = ctx.rec.lock().await;
            (r.goal.clone(), r.request.clone())
        };

        // ---- 1. extraction (GLiNER + rules; agents inherit their slice) --------
        let entities = self.stage_extract(ctx, &goal).await;
        // what the request names that is already there is input; what it names that is not is to be made (checked when the work is done)
        *ctx.named_before.lock() =
            planner::path_tokens(&goal).into_iter().filter(|p| !p.starts_with('/') && self.policy.workspace().join(p.trim_end_matches('/')).exists()).collect();
        // ---- 1b. conversation: what "it", "that file" and "my city" refer to ---------
        let is_member = ctx.rec.lock().await.team.as_ref().and_then(|t| t.link.as_ref()).is_some();
        let history = if is_member { Vec::new() } else { self.session_history(ctx).await };
        let (goal, entities) = self.stage_resolve(ctx, goal, entities, &history).await;
        // ---- 2. retrieval ---------------------------------------------------
        self.stage_retrieve(ctx, &goal, &entities, req.profile.unwrap_or_default(), &history).await;

        // ---- 3. route -------------------------------------------------------
        let mut state = self.decision_state(&goal, &entities);
        state.recent = ctx.base_ctx.lock().turns.iter().map(|(q, a)| format!("user: {q} → assistant: {a}")).collect();
        let mut routing = self.note(ctx, self.decider.route_task(state.clone()).await).await;
        // a request about an outside service may be served by an MCP server: attach the ones that fit (finding them if need be)
        if ctx.depth == 0 && !is_member && self.stage_mcp(ctx, &goal, &routing).await {
            routing.needs_tools = true;
        }
        ctx.rec.lock().await.route = Some(routing.clone());
        // ---- 3a. effort, and the request restated as a brief when it is worth one ----
        if !is_member {
            self.stage_effort(ctx, &goal, &routing, &history).await;
        }
        if self.cfg.economy_shadow_on() && !is_member && crate::shadow::sampled(&ctx.id, self.cfg.shadow_eval) {
            self.shadow_evaluate(ctx, &state, &routing).await;
        }
        if let Some(verdict) = routing.feedback.as_deref().filter(|_| !is_member) {
            self.apply_feedback(ctx, verdict, &goal, &history).await;
        }

        // ---- 3b. subagents -----------------------------------------------------
        let is_agent = ctx.rec.lock().await.team.as_ref().and_then(|t| t.link.as_ref()).is_some();
        if is_agent {
            // role → tool scope → worker slot (waits if the role's pool is busy)
            self.stage_assign_role(ctx, &goal, &entities, &routing).await?;
        } else if self.cfg.team.enabled && req.delegate != Some(false) && req.mode == ModeRequest::Auto {
            // automatic delegation: split the request across a team when the decision layer agrees
            if let Some(result) = self.stage_team(ctx, &goal, &entities, &state, req.delegate == Some(true)).await {
                return result;
            }
        }

        let mut mode_request = req.mode;

        // ---- 4. deterministic candidates -----------------------------------
        let metas = self.scoped_metas(ctx);
        let calls: Option<Vec<DirectCall>> =
            if req.mode == ModeRequest::Assisted || req.mode == ModeRequest::Escalated { None } else { bind_direct(&metas, &goal, &entities) };
        let skill = if matches!(req.mode, ModeRequest::Auto | ModeRequest::Direct) { self.find_skill(ctx, &goal, &entities).await } else { None };
        let skill_direct = skill.as_ref().map(|s| !s.plan.has_reasoning()).unwrap_or(false);

        // ---- 4b. conversation: nothing to run, so nothing to plan ----------------------
        if !is_agent && calls.is_none() && skill.is_none() && !routing.needs_tools && req.mode == ModeRequest::Auto {
            // The routing said no tools. A second question, to the same decision model, costs nothing: is any tool plainly relevant
            // ("the price of bitcoin now" is not a conversation)? Small talk is canned and never asks.
            let mut tstate = state.clone();
            tstate.tools = self.scoped_briefs(ctx);
            // (the built-in rules' tool scores are keyword heuristics: they are not trusted to overrule the routing)
            let relevant = routing.smalltalk.is_none()
                && self.decider.provider_name() == "open-model"
                && self.note(ctx, self.decider.select_tools(tstate).await).await.iter().any(|(_, p)| *p >= self.cfg.thresholds.tool_min_relevance + 0.2);
            if !relevant {
                // a reply needs no plan: the worker system answers it (planning is what the planner model is for)
                let outcome = self.run_chat(ctx, &goal, false, ExecMode::Assisted).await;
                if !ctx.reroute.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    return outcome;
                }
                // the reply handed the work back ("that has to be run as a task"): it is run as one, by the planner model
                self.emit(ctx, EventKind::Warning { message: "the reply said this needs a lookup or a command: running the request as a task".into() }).await;
                {
                    let mut r = ctx.rec.lock().await;
                    r.plan = None;
                    r.final_answer = None;
                    r.verification = None;
                }
                routing.needs_tools = true;
                mode_request = ModeRequest::Escalated;
            } else {
                self.emit(
                    ctx,
                    EventKind::Warning { message: "the routing said no tools were needed, but a tool is plainly relevant: handling it as a task".into() },
                )
                .await;
            }
        }

        // ---- 5. mode ---------------------------------------------------------
        let mut mstate = state.clone();
        mstate.mode_facts = Some(ModeFacts {
            direct_bindable: calls.is_some() || skill_direct,
            direct_tools: calls.as_ref().map(|c| c.iter().map(|x| x.tool.clone()).collect()).unwrap_or_default(),
            skill_score: skill.as_ref().map(|s| s.similarity),
            planner_available: self.models.has(Tier::Planner),
            worker_available: self.models.has(Tier::Worker),
            complexity: routing.complexity,
            risk: Some(routing.risk),
            task_type: routing.task_type.clone(),
            plan_min_complexity: self.cfg.thresholds.plan_min_complexity,
        });
        let choice = self.note(ctx, self.decider.select_mode(mstate, mode_request).await).await;
        let mut mode = choice.mode;
        let skill_id = skill.as_ref().map(|s| s.memory_id.clone());
        {
            let mut r = ctx.rec.lock().await;
            r.mode = Some(mode);
            r.mode_reason = Some(choice.reason.clone());
        }
        self.emit(ctx, EventKind::Mode { mode, reason: choice.reason.clone(), skill_id: skill_id.clone() }).await;

        // ---- 6. plan ---------------------------------------------------------
        let plan = match (&skill, mode) {
            (Some(s), _) if matches!(req.mode, ModeRequest::Auto | ModeRequest::Direct) && !(mode == ExecMode::Direct && s.plan.has_reasoning()) => {
                ctx.rec.lock().await.skill_id = Some(s.memory_id.clone());
                let mut plan = s.plan.clone();
                self.script_numbers(ctx, &mut plan.steps).await;
                plan
            }
            (_, ExecMode::Direct) => match &calls {
                Some(c) => planner::plan_from_calls(&goal, c),
                None => return Err("direct mode needs a deterministic tool binding, but none matched this request".into()),
            },
            _ => {
                let (plan, used_mode) = self.stage_model_plan(ctx, mode, &goal, &entities, &state, calls.as_deref()).await?;
                if used_mode != mode {
                    mode = used_mode;
                    ctx.rec.lock().await.mode = Some(mode);
                }
                plan
            }
        };
        {
            let allowed: Vec<String> = {
                let mut a = ctx.allowed.lock();
                if a.is_empty() || plan.source == PlanSource::Skill || plan.source == PlanSource::Direct {
                    *a = plan.steps.iter().filter_map(|s| s.tool.clone()).collect();
                }
                a.clone()
            };
            // direct / skill plans are re-validated like any other plan
            let remaining = self.remaining_budget(ctx).await;
            if let Err(errs) = planner::validate_plan(&plan.steps, &self.tools, &allowed, &remaining) {
                return Err(format!("plan rejected: {}", errs.join("; ")));
            }
        }
        // bounded plan sanity check by the decision layer (recorded; hard rules live in policy)
        let mut plan = plan;
        {
            let mut pstate = state.clone();
            pstate.plan_facts = Some(self.plan_facts(&plan));
            let p = self.note(ctx, self.decider.assess_plan(pstate).await).await;
            if p < 0.3 && plan.source == PlanSource::Quick && self.models.has(Tier::Planner) {
                // a one-step plan made without a planner, that the decision layer doubts, is not run to see: the planner plans it (seen:
                // "tell me the time" as `http_get` with no URL, p=0.04, run anyway, failed)
                self.emit(ctx, EventKind::Warning { message: format!("the one-step plan looks wrong (p={p:.2}): the planner model plans it instead") }).await;
                let (planned, used) = self.stage_model_plan(ctx, ExecMode::Escalated, &goal, &entities, &state, calls.as_deref()).await?;
                mode = used;
                ctx.rec.lock().await.mode = Some(mode);
                plan = planned;
            } else if p < 0.3 {
                self.emit(ctx, EventKind::Warning { message: format!("decision layer doubts this plan (p={p:.2}); execution continues under policy") }).await;
            }
        }
        // new work goes into a directory of its own, whatever the plan wrote (coding plan B3): the workspace is not rewound between tasks,
        // and an old project's leftovers (a stray tsconfig, page.jsx beside page.tsx) were inherited by every attempt
        self.own_directory(ctx, &goal, &mut plan).await;
        *ctx.dirs_before.lock() = Some(crate::workspace::top_dirs(self.policy.workspace()));
        // a brief plan's remaining work is the local system's: free, apart from what the planner flagged
        let any_brief = plan.steps.iter().any(|s| s.brief);
        plan.estimate = Some(self.cost.estimate_plan(&plan, self.uses_planner(mode) && !any_brief));
        {
            let mut r = ctx.rec.lock().await;
            if crate::implement::project_plan(&plan) {
                let before = (r.budget.max_seconds, r.budget.max_tool_calls);
                r.budget.for_project();
                if before != (r.budget.max_seconds, r.budget.max_tool_calls) {
                    tracing::info!(task = %ctx.id, seconds = r.budget.max_seconds, tool_calls = r.budget.max_tool_calls, "a project task: budget raised");
                }
            }
            r.plan = Some(plan.clone());
        }
        self.emit(ctx, EventKind::PlanCreated { plan }).await;
        self.persist(ctx).await;

        self.execute_and_conclude(ctx, &goal, mode).await
    }

    /// execute → verify (+ at most one continuation) → answer. Shared by fresh
    /// runs and by tasks resumed after a restart.
    pub(crate) async fn execute_and_conclude(self: &Arc<Self>, ctx: &Arc<TaskCtx>, goal: &str, mode: ExecMode) -> Result<(), String> {
        let phased = ctx.rec.lock().await.plan.as_ref().map(|p| p.steps.iter().any(|s| s.brief || s.how.is_some())).unwrap_or(false);
        if phased {
            self.emit(ctx, EventKind::Phase { phase: "acting".into(), detail: "the local system implements and runs each step of the plan".into() }).await;
        }
        let mut exec_err = self.execute_plan(ctx).await.err();
        if self.is_cancelled(ctx).await {
            return Err("cancelled".into());
        }
        // the code this task wrote is run and used before it is judged; what fails is repaired (a patched plan) and tested again
        let is_chat_plan = ctx.rec.lock().await.plan.as_ref().map(|p| p.source == PlanSource::Chat).unwrap_or(false);
        if exec_err.is_none() && !is_chat_plan {
            let mut round = 0u32;
            loop {
                let findings = self.stage_validate(ctx, goal, round).await;
                let failed: Vec<&crate::validate::Finding> = findings.iter().filter(|f| !f.ok).collect();
                let own = crate::validate::own_tests(&ctx.rec.lock().await.clone());
                let brief = (!failed.is_empty()).then(|| crate::validate::repair_brief(&failed, &own));
                *ctx.validation.lock() = findings.clone();
                let Some(brief) = brief else { break };
                if round >= self.cfg.validate.rounds || self.is_cancelled(ctx).await {
                    break;
                }
                let tier = ctx.rec.lock().await.mode.and_then(|m| self.planner_tier(m)).or_else(|| self.planner_tier(mode));
                let Some(tier) = tier else { break };
                round += 1;
                // a validation repair has a round of its own: the build's recovery may have spent the re-plans, and code seen broken
                // is the one thing most worth one more (seen: a page whose list id the script misspelt, left broken for want of budget)
                {
                    let mut r = ctx.rec.lock().await;
                    r.budget.max_replans = r.budget.max_replans.max(r.usage.replans + 1);
                }
                match self.replan(ctx, tier, goal, &brief, None).await {
                    Ok(true) => {
                        self.set_status(ctx, TaskStatus::Running).await;
                        exec_err = self.execute_plan(ctx).await.err();
                        if exec_err.is_some() || self.is_cancelled(ctx).await {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
        self.set_status(ctx, TaskStatus::Verifying).await;
        if phased {
            self.emit(ctx, EventKind::Phase { phase: "reviewing".into(), detail: "the result is judged against the request".into() }).await;
        }
        let mut verification = self.stage_verify(ctx).await;
        let is_chat = ctx.rec.lock().await.plan.as_ref().map(|p| p.source == PlanSource::Chat).unwrap_or(false);
        if exec_err.is_none()
            && !is_chat
            // the decision model's doubt alone is not a reason to run a planner round and more steps (a small model doubts a result in JSON):
            // something must also be unproven — a failed check, a step that was not verified
            && verification.status != VerificationStatus::Verified
            && verification.completion_confidence.map(|p| p < 0.35).unwrap_or(false)
            && let Ok(true) = self.continue_plan(ctx, goal).await
        {
            self.set_status(ctx, TaskStatus::Running).await;
            exec_err = self.execute_plan(ctx).await.err();
            self.set_status(ctx, TaskStatus::Verifying).await;
            verification = self.stage_verify(ctx).await;
        }
        // a continuation that was tried and not given (the planner could not be reached, or added nothing) left the task `Recovering`, from
        // which it cannot complete: it stayed non-terminal for good although its answer was given
        self.set_status(ctx, TaskStatus::Verifying).await;
        // a task whose result was checked and found not to do what was asked has not completed, whatever its steps reported: its status
        // says so (seen: five tasks "completed" with their verification failed, one with no project made at all)
        if exec_err.is_none() && verification.status == VerificationStatus::Failed && !verification.failed_checks.is_empty() {
            exec_err = Some(format!(
                "the result was checked and does not do what was asked: {}",
                verification.failed_checks.iter().take(3).map(|c| tokens::truncate_tokens(c, 40)).collect::<Vec<_>>().join("; ")
            ));
        }
        ctx.rec.lock().await.verification = Some(verification);
        let mode = ctx.rec.lock().await.mode.unwrap_or(mode);
        self.stage_answer(ctx, mode, exec_err.as_deref()).await;
        // what validation saw broken is said in the answer, whoever wrote it: a model that writes "everything works" from the steps that
        // ran must not be the last word (seen: "Nothing failed" over a page whose every API call the browser refused)
        let broken: Vec<String> = ctx
            .validation
            .lock()
            .iter()
            .filter(|f| !f.ok)
            .map(|f| format!("{} — {}", f.what, tokens::truncate_tokens(&f.evidence, 50).replace('\n', " ")))
            .collect();
        if !broken.is_empty() {
            let mut r = ctx.rec.lock().await;
            let a = r.final_answer.get_or_insert_with(String::new);
            a.push_str(&format!("\n\n⚠ Tested, and still not working:\n- {}", broken.join("\n- ")));
        }
        // what was held back for the user is said in the answer, whoever wrote it (a templated answer lists only what ran)
        let held = ctx.withheld.lock().clone();
        if !held.is_empty() {
            let mut r = ctx.rec.lock().await;
            let note = format!(
                "\n⚠ Left out — content from outside asked for it, your request did not: {}. Ask again naming it if you want it done.",
                held.iter()
                    .map(|h| {
                        // "<step> (refused: this removes tests — files that …)" → "removes tests"
                        let what = h.split_once("refused: this ").map(|(_, w)| w).unwrap_or(h);
                        what.split(" — ").next().unwrap_or(what).split(", read from").next().unwrap_or(what).to_string()
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            );
            let a = r.final_answer.get_or_insert_with(String::new);
            a.push_str(&note);
        }
        match exec_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Continue a task that was interrupted by a restart, from its checkpoint.
    pub(crate) async fn resume_task(self: Arc<Self>, ctx: Arc<TaskCtx>) {
        let outcome = match AssertUnwindSafe(self.resume_pipeline(&ctx)).catch_unwind().await {
            Ok(r) => r,
            Err(_) => Err("internal error: the resumed task panicked".to_string()),
        };
        self.finalize(&ctx, outcome).await;
        // a directory server that refused this task's calls for want of a login is forgotten now, not by the next task's search
        if !ctx.mcp.lock().is_empty()
            && let Some(hub) = self.mcp.get().cloned()
        {
            hub.forget_locked().await;
        }
        self.live.lock().remove(&ctx.id);
    }

    async fn resume_pipeline(self: &Arc<Self>, ctx: &Arc<TaskCtx>) -> Result<(), String> {
        // delegated steps that were mid-flight: what became of their agents?
        let mut agents: std::collections::HashMap<String, TaskRecord> = Default::default();
        let running: Vec<String> = {
            let r = ctx.rec.lock().await;
            r.plan
                .as_ref()
                .map(|p| {
                    p.steps
                        .iter()
                        .filter(|s| s.kind == StepKind::Agent && s.status == StepStatus::Running)
                        .filter_map(|s| s.args.get("child").and_then(|c| c.as_str()).map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        };
        for id in running {
            if let Ok(Some(c)) = self.store.get_task(&id).await {
                agents.insert(id, c);
            }
        }
        if ctx.rec.lock().await.team.as_ref().map(|t| t.link.is_none()).unwrap_or(false) {
            let _ = ctx.shared.set(Arc::new(crate::team::TeamShared::default()));
        }
        let (goal, mode) = {
            let mut r = ctx.rec.lock().await;
            let Some(plan) = r.plan.as_mut() else { return Err("interrupted by a restart before a plan existed".into()) };
            for s in &mut plan.steps {
                if s.kind == StepKind::Agent && s.status == StepStatus::Running {
                    let finished = s.args.get("child").and_then(|c| c.as_str()).and_then(|id| agents.get(id)).filter(|c| c.status == TaskStatus::Completed);
                    match finished {
                        // the agent completed before the restart: adopt its result
                        Some(c) => {
                            let answer = c.final_answer.clone().unwrap_or_default();
                            s.status = StepStatus::Succeeded;
                            s.summary = Some(tokens::compress_text(&answer, 300));
                            s.output = Some(answer);
                            s.evidence = vec![format!(
                                "child:{}:{}",
                                short(&c.task_id),
                                c.verification.as_ref().map(|v| format!("{:?}", v.status).to_lowercase()).unwrap_or_else(|| "unverified".into())
                            )];
                        }
                        // otherwise its outcome is unknown and its side effects cannot be ruled out
                        None => {
                            s.status = StepStatus::Failed;
                            s.error = Some("interrupted by a restart; the agent's outcome is unknown and it was not re-run".into());
                        }
                    }
                    continue;
                }
                match s.status {
                    // outcome unknown: never silently re-run something with side effects
                    StepStatus::Running => {
                        let side = s.tool.as_ref().and_then(|t| self.tools.meta(t)).map(|m| m.side_effects).unwrap_or(false);
                        if side {
                            s.status = StepStatus::Failed;
                            s.error = Some("interrupted by a restart; the outcome is unknown and the step was not re-run".into());
                        } else {
                            s.status = StepStatus::Pending;
                        }
                    }
                    StepStatus::WaitingApproval => s.status = StepStatus::Pending,
                    _ => {}
                }
            }
            for a in r.approvals.iter_mut().filter(|a| a.status == ApprovalStatus::Pending) {
                a.status = ApprovalStatus::Expired;
            }
            let allowed: Vec<String> = r.plan.as_ref().map(|p| p.steps.iter().filter_map(|s| s.tool.clone()).collect()).unwrap_or_default();
            *ctx.allowed.lock() = allowed;
            (r.goal.clone(), r.mode.unwrap_or(ExecMode::Assisted))
        };
        self.set_status(ctx, TaskStatus::Running).await;
        self.emit(ctx, EventKind::Warning { message: "task resumed after a restart".into() }).await;
        self.execute_and_conclude(ctx, &goal, mode).await
    }

    fn plan_facts(&self, plan: &Plan) -> PlanFacts {
        let side = plan.steps.iter().filter(|s| s.tool.as_ref().and_then(|t| self.tools.meta(t)).map(|m| m.side_effects).unwrap_or(false)).count();
        let max_risk = plan.steps.iter().filter_map(|s| s.tool.as_ref().and_then(|t| self.tools.meta(t))).map(|m| m.risk).max();
        PlanFacts {
            steps: plan.steps.len(),
            tool_steps: plan.tool_steps(),
            reasoning_steps: plan.steps.len() - plan.tool_steps(),
            side_effect_steps: side,
            max_risk,
            // the decision model is free and judges only what it can see: the steps, in words, not just their tool names
            summary: plan
                .steps
                .iter()
                .map(|s| format!("{} {}: {}", s.id, s.tool.as_deref().unwrap_or("think"), tokens::truncate_tokens(&s.description, 60)))
                .collect::<Vec<_>>()
                .join("; "),
        }
    }

    // ------------------------------------------------------------ stages ----

    async fn stage_extract(&self, ctx: &Arc<TaskCtx>, goal: &str) -> Vec<Entity> {
        // an agent inherits the entities of its sub-goal from the coordinator: no extractor call
        let inherited = ctx.rec.lock().await.team.as_ref().and_then(|t| t.link.as_ref()).map(|l| l.entities.clone()).filter(|e| !e.is_empty());
        if let Some(entities) = inherited {
            ctx.rec.lock().await.entities = entities.clone();
            self.emit(ctx, EventKind::Extraction { entities: entities.clone(), backend: "inherited".into(), latency_ms: 0 }).await;
            return entities;
        }
        let labels = dfae_extract::labels_for(None);
        let res = self.extractor.extract(ExtractionRequest { text: goal.to_string(), labels, threshold: 0.4 }).await;
        let (entities, backend, latency, cached) = match res {
            Ok(r) => (r.entities, r.backend, r.latency_ms, r.cached),
            Err(e) => {
                self.emit(ctx, EventKind::Warning { message: format!("entity extraction failed: {e}") }).await;
                (vec![], "none".into(), 0, false)
            }
        };
        if backend.contains("gliner") {
            self.add_ledger(
                ctx,
                LedgerEntry {
                    ts: Utc::now(),
                    component: Component::Gliner,
                    model: backend.clone(),
                    purpose: "extract".into(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cached_tokens: 0,
                    prefixed: false,
                    latency_ms: latency,
                    cached,
                    origin: None,
                    reasoning_tokens: 0,
                    cache_write_tokens: 0,
                    cost_usd: None,
                },
            )
            .await;
        }
        ctx.rec.lock().await.entities = entities.clone();
        self.emit(ctx, EventKind::Extraction { entities: entities.clone(), backend, latency_ms: latency }).await;
        entities
    }

    /// Earlier finished turns of this conversation (oldest first), without sub-agent tasks.
    pub(crate) async fn session_history(&self, ctx: &Arc<TaskCtx>) -> Vec<TaskRecord> {
        let session = ctx.rec.lock().await.session_id.clone();
        let mut v: Vec<TaskRecord> = self
            .store
            .list_tasks(60)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|t| t.session_id == session && t.task_id != ctx.id && t.status.is_terminal() && t.team.as_ref().and_then(|x| x.link.as_ref()).is_none())
            .collect();
        v.sort_by_key(|t| t.created_at);
        v
    }

    /// Does the request lean on something said earlier ("it", "that file", "my city")? The decision model is shown what
    /// exists and decides whether and which; the code then makes that explicit before anything else reads the request.
    /// How much effort the request gets (see `brief::Effort`), and its brief. The brief is one small call of the worker model, made only
    /// for requests complex enough that a misread costs more than it does.
    async fn stage_effort(&self, ctx: &Arc<TaskCtx>, goal: &str, routing: &Routing, history: &[TaskRecord]) {
        use crate::brief::{BRIEF_MIN_COMPLEXITY, BRIEF_SYSTEM, Effort, corrected, render, schema};
        let effort = Effort::from_complexity(routing.complexity);
        let deep_build = effort == Effort::Deep && routing.changes;
        {
            let mut r = ctx.rec.lock().await;
            r.effort = Some(format!("{} (complexity {:.2})", effort.as_str(), routing.complexity));
            // a project is given the project's budget from the start, not after its first build has been seen
            if deep_build {
                r.budget.for_project();
            }
        }
        let wanted = match self.cfg.brief.as_str() {
            "off" => false,
            "always" => true,
            _ => effort != Effort::Light && routing.complexity >= BRIEF_MIN_COMPLEXITY && routing.needs_tools && routing.smalltalk.is_none(),
        };
        let mut detail = format!("{} effort (complexity {:.2}){}", effort.as_str(), routing.complexity, if deep_build { ", project budget" } else { "" });
        if wanted && let Some(tier) = self.pick_tier(ExecMode::Assisted) {
            let recent: Vec<String> = history
                .iter()
                .rev()
                .take(2)
                .rev()
                .map(|t| format!("user: {} → assistant: {}", tokens::truncate_tokens(&t.goal, 40), tokens::truncate_tokens(t.final_answer.as_deref().unwrap_or(""), 60)))
                .collect();
            let mut user = format!("REQUEST: {}", tokens::truncate_tokens(goal, 1500));
            if !recent.is_empty() {
                user.push_str(&format!("\nEARLIER IN THE CONVERSATION: {}", recent.join(" | ")));
            }
            let mut req = self.gen_request(tier, BRIEF_SYSTEM, user, "brief");
            req.json = true;
            req.schema = Some(schema());
            req.schema_strict = true;
            req.max_tokens = req.max_tokens.max(700);
            if let Ok(v) = self.gen_json(ctx, tier, req).await
                && let Some(mut b) = render(&v)
            {
                if let Some(c) = corrected(&v, goal) {
                    b = format!("Request, typos fixed: {c}\n{b}");
                }
                ctx.base_ctx.lock().brief = Some(b.clone());
                ctx.rec.lock().await.brief = Some(b.clone());
                detail.push_str(&format!("; brief: {}", tokens::truncate_tokens(b.lines().find(|l| l.starts_with("Goal:")).unwrap_or(""), 40)));
            }
        }
        self.emit(ctx, EventKind::Phase { phase: "effort".into(), detail }).await;
    }

    async fn stage_resolve(&self, ctx: &Arc<TaskCtx>, goal: String, entities: Vec<Entity>, history: &[TaskRecord]) -> (String, Vec<Entity>) {
        let facts = session::facts_from(history.iter());
        let own_place = entities.iter().find(|e| e.label == "location").map(|e| e.text.clone());
        let has_code = session::artifacts_from(history).iter().any(|(n, _, _)| n == "prev_code");
        let (known, options) = session::known_things(&facts, own_place.as_deref(), has_code);
        if options.is_empty() {
            return (goal, entities); // nothing was said that a request could refer to
        }
        let mut st = self.decision_state(&goal, &entities);
        st.known = known;
        st.recent = history
            .iter()
            .rev()
            .take(4)
            .rev()
            .map(|t| {
                format!("user: {} → assistant: {}", tokens::truncate_tokens(&t.goal, 60), tokens::truncate_tokens(t.final_answer.as_deref().unwrap_or(""), 100))
            })
            .collect();
        let Some(kind) = self.note(ctx, self.decider.resolve_reference(st, &options).await).await else { return (goal, entities) };
        let (new_goal, new_entities, notes) = session::apply(&goal, &entities, &facts, own_place.as_deref(), &kind);
        if notes.is_empty() {
            return (goal, entities);
        }
        {
            let mut r = ctx.rec.lock().await;
            r.goal = new_goal.clone();
            r.entities = new_entities.clone();
        }
        self.emit(ctx, EventKind::Repaired { step_id: "goal".into(), note: format!("understood from the conversation: {}", notes.join("; ")) }).await;
        (new_goal, new_entities)
    }

    /// What the agent can do, in a few words (tool categories).
    pub(crate) fn capabilities(&self, ctx: &Arc<TaskCtx>) -> String {
        let mut cats: Vec<String> = self.scoped_metas(ctx).into_iter().map(|m| m.category).collect();
        cats.sort();
        cats.dedup();
        cats.join(", ")
    }

    /// A conversational turn: one reply, no planning. `gap` = a tool-shaped request no tool fits.
    async fn run_chat(self: &Arc<Self>, ctx: &Arc<TaskCtx>, goal: &str, gap: bool, mode: ExecMode) -> Result<(), String> {
        let reason = if mode == ExecMode::Escalated {
            "conversation of medium or higher complexity: the planner model answers".to_string()
        } else {
            "conversation: no tool needed, so no plan".to_string()
        };
        {
            let mut r = ctx.rec.lock().await;
            r.mode = Some(mode);
            r.mode_reason = Some(reason.clone());
        }
        self.emit(ctx, EventKind::Mode { mode, reason, skill_id: None }).await;
        let mut plan = planner::chat_plan(goal, gap);
        plan.estimate = Some(self.cost.estimate_plan(&plan, self.uses_planner(mode)));
        ctx.rec.lock().await.plan = Some(plan.clone());
        self.emit(ctx, EventKind::PlanCreated { plan }).await;
        self.persist(ctx).await;
        self.execute_and_conclude(ctx, goal, mode).await
    }

    async fn stage_retrieve(&self, ctx: &Arc<TaskCtx>, goal: &str, entities: &[Entity], profile: ContextProfile, history: &[TaskRecord]) {
        let session = ctx.rec.lock().await.session_id.clone();
        let cands = self
            .store
            .retrieve(MemoryQuery {
                text: goal.to_string(),
                kinds: vec![MemoryKind::Episodic, MemoryKind::Semantic],
                limit: 12,
                session_id: Some(session.clone()),
            })
            .await
            .unwrap_or_default();
        // a fact a newer one replaced is history, not knowledge; a lesson that has hurt more than it helped is retired
        let retired = |md: &serde_json::Value| md["harmful"].as_u64().unwrap_or(0) >= md["helpful"].as_u64().unwrap_or(0) + 2;
        let cands: Vec<ScoredMemory> = cands.into_iter().filter(|c| c.item.metadata.get("superseded_by").is_none() && !retired(&c.item.metadata)).collect();
        let ranked: Vec<_> = dedupe_memories(rank_memories(cands, entities)).into_iter().filter(|m| m.relevant()).take(6).collect();
        let refs: Vec<RetrievedRef> = ranked
            .iter()
            .map(|m| RetrievedRef {
                id: m.item.id.clone(),
                kind: m.item.kind.as_str().into(),
                score: m.score,
                preview: tokens::truncate_tokens(&m.item.text, 24),
            })
            .collect();
        // earlier turns of the same session (cheap conversational continuity)
        let mut prior: Vec<String> = Vec::new();
        for t in history.iter().rev().take(4).rev() {
            prior.push(format!("{} → {}", tokens::truncate_tokens(&t.goal, 24), tokens::truncate_tokens(t.final_answer.as_deref().unwrap_or(""), 30)));
        }
        let turns: Vec<(String, String)> = history
            .iter()
            .rev()
            .take(8)
            .rev()
            .map(|t| (tokens::truncate_tokens(&t.goal, 150), tokens::truncate_tokens(t.final_answer.as_deref().or(t.error.as_deref()).unwrap_or(""), 250)))
            .collect();
        let upstream = ctx
            .rec
            .lock()
            .await
            .team
            .as_ref()
            .and_then(|t| t.link.as_ref())
            .map(|l| l.upstream.iter().map(|u| (u.label.clone(), u.summary.clone())).collect())
            .unwrap_or_default();
        let artifacts = session::artifacts_from(history);
        *ctx.base_ctx.lock() = ContextBase { memories: ranked, prior_turns: prior, turns, artifacts, upstream, template: None, brief: None };
        if profile != ContextProfile::Minimal {
            ctx.rec.lock().await.retrieved = refs.clone();
            self.emit(ctx, EventKind::Retrieval { items: refs }).await;
        }
    }

    /// Context text for prompts (rebuilt from the current task state).
    /// The context a model is given. A self-hosted model (free per token) always gets the fullest profile;
    /// the external one the smallest that fits the task — unless the request pinned a profile.
    pub(crate) async fn context_text(&self, ctx: &Arc<TaskCtx>, include_observations: bool, tier: Tier) -> String {
        let base = ctx.base_ctx.lock().clone();
        let r = ctx.rec.lock().await;
        let obs: Vec<(String, String)> = if include_observations {
            r.plan
                .as_ref()
                .map(|p| {
                    p.steps
                        .iter()
                        .filter(|s| s.status == StepStatus::Succeeded)
                        .map(|s| {
                            (
                                format!("{} {}", s.id, s.tool.as_deref().unwrap_or(if s.kind == StepKind::Agent { "agent" } else { "reasoning" })),
                                s.summary.clone().unwrap_or_default(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            vec![]
        };
        // every context token is billed (planner and worker alike): the profile follows the request's complexity
        let profile = r.request.profile.unwrap_or(match r.route.as_ref().map(|x| x.complexity).unwrap_or(0.3) {
            c if c >= 0.65 => ContextProfile::Reasoning,
            c if c < 0.25 => ContextProfile::Minimal,
            _ => ContextProfile::Standard,
        });
        let pkg = build_context(&ContextInput {
            goal: &r.goal,
            entities: &r.entities,
            memories: &base.memories,
            prior_turns: &base.prior_turns,
            observations: &obs,
            upstream: &base.upstream,
            profile,
        });
        let mut text = format!("{}\n{}", now_line(self.cfg.routines.timezone.as_deref()), pkg.render());
        // a custom agent works as its instructions say: every model it calls is told first
        if let Some(p) = r.team.as_ref().and_then(|t| t.link.as_ref()).and_then(|l| l.profile.as_ref()).filter(|p| !p.instructions.is_empty()) {
            text = format!(
                "YOU ARE AGENT \"{}\"{}. HOW YOU WORK: {}\n{text}",
                p.name,
                if p.description.is_empty() { String::new() } else { format!(" ({})", p.description) },
                p.instructions
            );
        }
        if tier == Tier::Planner
            && let Some(t) = &base.template
        {
            text.push('\n');
            text.push_str(t);
        }
        // what "it", "that code" and "the page above" can refer to, by name: a step uses `{{prev_code}}`, nobody copies the code
        if !base.artifacts.is_empty() {
            let list = base.artifacts.iter().map(|(n, _, d)| format!("{n} = {d}")).collect::<Vec<_>>().join("; ");
            text.push_str(&format!("\nVALUES from the conversation (write {{{{name}}}} in an argument or a step instead of copying them): {list}"));
        }
        text
    }

    /// A verified plan for a request close in meaning but not in shape (a paraphrase, the same job on other things): it cannot replay,
    /// but the planner is shown it as a worked example to adapt (cf. agentic plan caching). Only a skill that has worked more often
    /// than not, and only a close semantic match (measured: right matches 0.54-1.0, wrong ones up to 0.62).
    async fn find_template(&self, ctx: &Arc<TaskCtx>, goal: &str, entities: &[Entity]) {
        if ctx.base_ctx.lock().template.is_some() {
            return;
        }
        let masked = skills::mask_request(goal, &skills::slot_values(goal, entities));
        let Ok(cands) = self.store.retrieve(MemoryQuery { text: masked, kinds: vec![MemoryKind::Procedural], limit: 3, session_id: None }).await else {
            return;
        };
        for c in cands.into_iter().filter(|c| c.semantic && c.similarity >= 0.65) {
            let Some(skill) = c.item.metadata.get("skill").and_then(|v| serde_json::from_value::<skills::Skill>(v.clone()).ok()) else { continue };
            if skill.successes <= skill.failures {
                continue;
            }
            let steps: Vec<String> = skill
                .template
                .steps
                .iter()
                // a slot is shown as <name>: `{{slot:x}}` looks like a value the plan could use by name
                .map(|s| {
                    let d = tokens::truncate_tokens(&s.description, 40).replace("{{slot:", "<").replace("}}", ">");
                    format!("{} {}: {d}", s.id, s.tool.as_deref().unwrap_or("reasoning"))
                })
                .collect();
            ctx.base_ctx.lock().template = Some(format!(
                "A PLAN THAT WORKED FOR A SIMILAR REQUEST (\"{}\"; adapt it to this request — its values are not this request's): {}",
                tokens::truncate_tokens(&skill.masked_request, 40),
                steps.join("; ")
            ));
            return;
        }
    }

    async fn find_skill(&self, ctx: &Arc<TaskCtx>, goal: &str, entities: &[Entity]) -> Option<SkillMatch> {
        let slots = skills::slot_values(goal, entities);
        let masked = skills::mask_request(goal, &slots);
        let masked_now = masked.clone();
        let cands = self.store.retrieve(MemoryQuery { text: masked, kinds: vec![MemoryKind::Procedural], limit: 3, session_id: None }).await.ok()?;
        for c in cands {
            // a skill replays on a request of the same shape: the wording, not only the meaning (the candidates are found by meaning)
            if c.shape_similarity < self.cfg.thresholds.skill_min_similarity {
                continue;
            }
            let Some(skill) = c.item.metadata.get("skill").and_then(|v| serde_json::from_value::<skills::Skill>(v.clone()).ok()) else { continue };
            // a skill of intents is phrased for the request it came from: it applies only to the same request with other values
            if skill.intent && skills::shape(&skill.masked_request) != skills::shape(&masked_now) {
                continue;
            }
            // a plan learnt without the outside service this task has attached does not use it, and the service is why it is attached
            let attached: Vec<String> = ctx.mcp.lock().iter().cloned().collect();
            let uses_attached = |p: &Plan| p.steps.iter().filter_map(|s| s.tool.as_deref()).any(|t| dfae_mcp::server_of(t).is_some_and(|s| attached.iter().any(|a| a == s)));
            if let Some(plan) = skills::instantiate(&skill, goal, entities)
                .filter(|p| p.steps.iter().filter_map(|s| s.tool.as_deref()).all(|t| ctx.in_scope(t)))
                .filter(|p| attached.is_empty() || uses_attached(p))
            {
                return Some(SkillMatch { memory_id: c.item.id, similarity: c.similarity, plan });
            }
        }
        None
    }

    /// Ask the decision layer which tools matter, then have a model plan with
    /// only those tools in its prompt. Returns the plan and the mode actually used.
    async fn stage_model_plan(
        self: &Arc<Self>,
        ctx: &Arc<TaskCtx>,
        mode: ExecMode,
        goal: &str,
        entities: &[Entity],
        base_state: &DecisionState,
        calls: Option<&[DirectCall]>,
    ) -> Result<(Plan, ExecMode), String> {
        let is_member = ctx.rec.lock().await.team.as_ref().and_then(|t| t.link.as_ref()).is_some();
        let has_planner = self.models.has(Tier::Planner);
        // With a planner, a request that is not a quick one is planned by it — and the planner sees the *whole* tool catalogue.
        // What a small decision model judges "relevant" per tool is not allowed to hide a tool from it: a plan without `fs_write`
        // writes files with shell heredocs. The decision layer picks tools only for what the worker system does alone.
        let quick = mode == ExecMode::Assisted && has_planner && !is_member;
        let planner_plans = has_planner && !quick;
        if planner_plans {
            self.find_template(ctx, goal, entities).await;
            // how hard the planner thinks: as hard as the request is (the decision model's complexity score)
            let complexity = ctx.rec.lock().await.route.as_ref().map(|r| r.complexity).unwrap_or(0.5);
            let p = &self.cfg.planner;
            let effort = match crate::brief::Effort::from_complexity(complexity) {
                crate::brief::Effort::Light => p.reasoning_simple.clone().or_else(|| p.reasoning.clone()),
                crate::brief::Effort::Deep => p.reasoning_complex.clone().or_else(|| p.reasoning.clone()),
                crate::brief::Effort::Standard => p.reasoning.clone(),
            };
            *ctx.planner_effort.lock() = effort;
        }
        let (allowed, top_tool): (Vec<String>, Option<String>) = if planner_plans {
            (self.scoped_metas(ctx).into_iter().map(|m| m.name).collect(), None)
        } else {
            // tool selection (decision layer), unioned with deterministic matches
            let mut tstate = base_state.clone();
            tstate.tools = self.scoped_briefs(ctx);
            let picked = self.note(ctx, self.decider.select_tools(tstate).await).await;
            let top_tool = picked.first().map(|(n, _)| n.clone());
            let mut allowed: Vec<String> = picked.into_iter().map(|(n, _)| n).collect();
            for c in calls.unwrap_or(&[]) {
                if !allowed.contains(&c.tool) {
                    allowed.push(c.tool.clone());
                }
            }
            // tools that are only useful together: a model that edits must be able to read and find, one that
            // starts a background job must be able to read its output and stop it
            for name in allowed.clone() {
                for friend in planner::companions(&name) {
                    // background-job tools only exist for a shell that can start jobs
                    let relevant =
                        !friend.starts_with("shell_") || self.tools.meta("shell").map(|m| m.params.iter().any(|p| p.name == "background")).unwrap_or(false);
                    if relevant && self.tools.meta(friend).is_some() && ctx.in_scope(friend) && !allowed.iter().any(|a| a == friend) {
                        allowed.push((*friend).to_string());
                    }
                }
            }
            // an answer that changes over time cannot come from memory: the web tools are available to it whatever the ranking said
            if ctx.rec.lock().await.route.as_ref().is_some_and(|r| r.fresh_data) {
                for m in self.scoped_metas(ctx).into_iter().filter(|m| m.category == "web") {
                    if !allowed.contains(&m.name) {
                        allowed.push(m.name);
                    }
                }
            }
            (allowed, top_tool)
        };
        // no tool fits: this is a conversation (or a request we have no tool for) — answer it, don't plan it
        if allowed.is_empty() && !is_member {
            return Ok((planner::chat_plan(goal, true), ExecMode::Assisted));
        }
        *ctx.allowed.lock() = allowed.clone();

        // The decision model said this needs no plan: one step, made here without asking anyone to plan it. The best-fitting
        // tool (or none: the local model writes the reply) is the step; the local system binds its arguments just before it
        // runs. If that is not enough, the step fails and the planner model re-plans with the actual result in hand.
        if quick {
            // information that changes over time lives on the web: the decision model said so (`fresh_data`), so a web tool leads
            let fresh = ctx.rec.lock().await.route.as_ref().is_some_and(|r| r.fresh_data);
            let web = fresh.then(|| allowed.iter().find(|n| self.tools.meta(n).is_some_and(|m| m.category == "web") && ctx.in_scope(n)).cloned()).flatten();
            let tool = web.or(top_tool).filter(|t| ctx.in_scope(t));
            let mut step = match &tool {
                Some(t) => Step::tool("s1", t, goal, json!({})),
                None => Step::reasoning("s1", goal),
            };
            step.brief = true;
            let mut steps = vec![step];
            // A lookup returns raw material (search results, a file): the user is owed the answer, written by the worker model from it.
            // A tool that changes something reports itself in one line.
            if tool.as_deref().and_then(|t| self.tools.meta(t)).is_some_and(|m| !m.side_effects) {
                let mut answer = Step::reasoning("s2", &format!("answer the request from the result of s1: {goal}"));
                answer.brief = true;
                answer.depends_on = vec!["s1".into()];
                steps.push(answer);
            }
            return Ok((Plan { goal: goal.into(), steps, source: PlanSource::Quick, revision: 0, estimate: None, report: None }, ExecMode::Assisted));
        }

        let budget = ctx.rec.lock().await.budget.clone();
        let mut tier = self
            .planner_tier(mode)
            .ok_or("no language model is configured (set WORKER_BASE_URL or PLANNER_API_KEY) and this request cannot be handled deterministically")?;
        let mut used_mode = if tier == Tier::Planner { ExecMode::Escalated } else { mode };
        let mut last_err = String::new();
        for attempt in 0..2 {
            let ctx_text = self.context_text(ctx, false, tier).await;
            // a self-hosted model gets parameter help and worked examples; the paid one gets the leanest prompt
            // planning phase: the planner model writes a brief plan of intents (no arguments: the local system
            // supplies them step by step); a self-hosted planner writes a concrete plan as before
            let brief = tier == Tier::Planner;
            if brief {
                self.emit(
                    ctx,
                    EventKind::Phase { phase: "planning".into(), detail: "the planner model writes a brief plan; the local system will carry it out".into() },
                )
                .await;
            }
            let ctx_text = format!("{ctx_text}{}", self.workspace_line(ctx).await);
            let purpose = if attempt == 0 { "plan" } else { "plan_escalated" };
            let req = if brief {
                self.brief_request(ctx, &ctx_text, budget.max_steps.min(12), None, purpose)
            } else {
                let sigs = self.tools.signatures_detailed(&allowed);
                let user = prompts::plan_user(&sigs, &ctx_text, budget.max_steps.min(12));
                let mut req = self.gen_request(tier, prompts::PLAN_SYSTEM_LOCAL, user, purpose);
                req.json = true;
                req
            };
            let source = if tier == Tier::Planner { PlanSource::Planner } else { PlanSource::Worker };
            match self.try_plan(ctx, tier, req, goal, source, &allowed, brief).await {
                Ok((steps, report)) => {
                    let _ = entities;
                    return Ok((Plan { goal: goal.into(), steps, source, revision: 0, estimate: None, report }, used_mode));
                }
                Err(e) => {
                    last_err = e;
                    // the planner model cannot be reached (down, rate-limited): the worker model plans instead
                    if tier == Tier::Planner
                        && self.models.has(Tier::Worker)
                        && self.cfg.economy.plan_fallback_worker
                        && last_err.contains("model request failed")
                    {
                        self.emit(
                            ctx,
                            EventKind::Warning { message: format!("the planner model is unavailable ({last_err}); the worker model plans instead") },
                        )
                        .await;
                        tier = Tier::Worker;
                        used_mode = ExecMode::Assisted;
                        continue;
                    }
                    // one escalation to the planner model, if there is one
                    if tier == Tier::Worker && self.models.has(Tier::Planner) {
                        self.emit(
                            ctx,
                            EventKind::Warning { message: format!("worker model plan failed ({last_err}); escalating the plan to the planner model") },
                        )
                        .await;
                        tier = Tier::Planner;
                        used_mode = ExecMode::Escalated;
                    } else {
                        break;
                    }
                }
            }
        }
        let hint = if self.models.has(Tier::Planner) && self.models.has(Tier::Worker) && !self.cfg.economy.plan_fallback_worker {
            " (planning is always the planner model's; DFAE_PLAN_FALLBACK=worker lets the local model plan when it cannot be reached)"
        } else {
            ""
        };
        Err(format!("could not produce a valid plan: {last_err}{hint}"))
    }

    /// Generate → parse → validate, with a single repair round naming the problems.
    #[allow(clippy::too_many_arguments)]
    async fn try_plan(
        &self,
        ctx: &Arc<TaskCtx>,
        tier: Tier,
        mut req: GenerationRequest,
        goal: &str,
        source: PlanSource,
        allowed: &[String],
        brief: bool,
    ) -> Result<(Vec<Step>, Option<String>), String> {
        let _ = allowed; // the live list is ctx.allowed: admitting a tool below widens it
        let v = self.gen_json(ctx, tier, req.clone()).await?;
        let problems = match self.read_plan(ctx, &v, goal, source, brief, true).await {
            Ok(done) => return Ok(done),
            Err(problems) => problems,
        };
        req.messages.push(Message::assistant(tokens::truncate_tokens(&v.to_string(), 500)));
        req.messages.push(Message::user(format!("The plan has problems:\n- {}\nReturn the corrected plan (the same JSON shape).", problems.join("\n- "))));
        req.purpose = "plan_repair".into();
        let v2 = self.gen_json(ctx, tier, req).await?;
        // the second attempt is judged on validity alone: a plan that is merely less ambitious is still a plan
        self.read_plan(ctx, &v2, goal, source, brief, false).await.map_err(|e| e.join("; "))
    }

    /// A planner's reply → typed steps (repairing what code can, saying so), → validated steps and the pre-written reply.
    /// `Err` is what to tell the planner.
    async fn read_plan(
        &self,
        ctx: &Arc<TaskCtx>,
        v: &Value,
        goal: &str,
        source: PlanSource,
        brief: bool,
        expect_effect: bool,
    ) -> Result<(Vec<Step>, Option<String>), Vec<String>> {
        let (value, parsed) = if brief {
            let tools: Vec<String> = self.tools.names().into_iter().filter(|n| ctx.in_scope(n)).collect();
            let (doc, reading) = crate::plandoc::PlanDoc::from_value(v, &tools).map_err(|r| r.issues)?;
            for note in &reading.repairs {
                self.emit(ctx, EventKind::Repaired { step_id: "plan".into(), note: note.clone() }).await;
            }
            let value = doc.to_value();
            let parsed = planner::parse_brief_plan(&value, goal, source, "", &self.tools);
            (value, parsed)
        } else {
            (v.clone(), planner::parse_plan(v, goal, source, "", &self.tools))
        };
        let steps = parsed.map_err(|e| vec![e])?;
        let steps = self.finish_plan(ctx, steps, goal, expect_effect).await?;
        let report = if self.cfg.economy.plan_report { planner::plan_report(&value, &steps) } else { None };
        Ok((steps, report))
    }

    /// A request for something new whose plan writes into an existing, non-empty directory the request does not name: the plan is moved
    /// to a directory named for the request, in code (no planner call). Every path, cwd and expectation follows.
    async fn own_directory(&self, ctx: &Arc<TaskCtx>, goal: &str, plan: &mut Plan) {
        use crate::workspace::{free_dir, move_dir_in, new_work, slug, top_dirs};
        if !new_work(goal) {
            return;
        }
        let ws = self.policy.workspace();
        let goal_l = goal.to_lowercase();
        let texts = |s: &Step| {
            let mut t = vec![s.description.clone(), s.expect.clone().unwrap_or_default()];
            if let Some(m) = s.args.as_object() {
                t.extend(m.values().filter_map(|v| v.as_str()).map(str::to_string));
            }
            t
        };
        let used = top_dirs(ws).into_iter().find(|d| {
            let full = ws.join(d);
            std::fs::read_dir(&full).is_ok_and(|mut rd| rd.next().is_some())
                && !goal_l.contains(&d.to_lowercase())
                && plan.steps.iter().any(|s| texts(s).iter().any(|t| move_dir_in(t, d, "\u{1}") != *t))
        });
        let Some(old) = used else { return };
        let new = free_dir(ws, &slug(goal));
        for s in &mut plan.steps {
            s.description = move_dir_in(&s.description, &old, &new);
            s.expect = s.expect.as_deref().map(|e| move_dir_in(e, &old, &new));
            if let serde_json::Value::Object(m) = &mut s.args {
                for v in m.values_mut() {
                    if let serde_json::Value::String(t) = v {
                        *t = if t.trim_end_matches('/') == old { new.clone() } else { move_dir_in(t, &old, &new) };
                    }
                }
            }
        }
        self.emit(
            ctx,
            EventKind::Repaired {
                step_id: "plan".into(),
                note: format!("new work gets its own directory: the plan wrote into the existing {old}/, it now uses {new}/"),
            },
        )
        .await;
    }

    /// What the workspace holds, one line, for a request that has to touch it (empty when the request needs no tools).
    pub(crate) async fn workspace_line(&self, ctx: &Arc<TaskCtx>) -> String {
        if !self.cfg.economy.workspace_snapshot {
            return String::new();
        }
        let needs_tools = ctx.rec.lock().await.route.as_ref().map(|r| r.needs_tools).unwrap_or(false);
        if !needs_tools {
            return String::new();
        }
        let s = crate::workspace::snapshot(self.policy.workspace(), 24);
        let ports = self.ports_line().await;
        let runtimes = self.runtimes_line().await;
        let recipe = self.recipe_line(ctx).await;
        if s.is_empty() { format!("{runtimes}{ports}{recipe}") } else { format!("\n{s}{runtimes}{ports}{recipe}") }
    }

    /// The pinned recipe card for a framework the request names (coding plan B2), in the user message only, only on a match.
    async fn recipe_line(&self, ctx: &Arc<TaskCtx>) -> String {
        if self.policy.config().shell.mode != dfae_tools::ShellMode::Sandbox {
            return String::new();
        }
        let goal = ctx.rec.lock().await.goal.clone();
        let Some(recipe) = crate::recipes::matching(&goal) else { return String::new() };
        tracing::info!(task = %ctx.id, recipe = recipe.name, "a recipe card goes to the planner");
        let ws = self.policy.workspace();
        let base = crate::workspace::slug(&goal);
        let dir = if crate::workspace::new_work(&goal) { crate::workspace::free_dir(ws, &base) } else { base };
        let mut port = 8000;
        for p in 8000u16..=8010 {
            let up =
                tokio::time::timeout(std::time::Duration::from_millis(200), tokio::net::TcpStream::connect(("127.0.0.1", p))).await.is_ok_and(|r| r.is_ok());
            if !up {
                port = p;
                break;
            }
        }
        crate::recipes::card_for(&goal, &dir, port).unwrap_or_default()
    }

    /// Which runtimes the shell has, with their versions: a plan that scaffolds a project, picks a framework version or writes code for a
    /// language level is better when it knows what is installed (and a missing one is a step to install, not a surprise).
    pub(crate) async fn runtimes_line(&self) -> String {
        if self.policy.config().shell.mode != dfae_tools::ShellMode::Sandbox {
            return String::new();
        }
        let line = self
            .runtimes
            .get_or_init(|| async {
                let env = dfae_tools::shell_env(&self.policy);
                let mut found: Vec<String> = Vec::new();
                for (name, cmd, args) in [
                    ("node", "node", "--version"),
                    ("npm", "npm", "--version"),
                    ("python", "python3", "--version"),
                    ("go", "go", "version"),
                    ("rust", "rustc", "--version"),
                ] {
                    let out = tokio::time::timeout(
                        std::time::Duration::from_secs(3),
                        tokio::process::Command::new(cmd).arg(args).env_clear().envs(env.iter().cloned()).stdin(std::process::Stdio::null()).output(),
                    )
                    .await;
                    if let Ok(Ok(o)) = out
                        && o.status.success()
                        && let Some(v) = String::from_utf8_lossy(&o.stdout)
                            .split_whitespace()
                            .find(|w| w.chars().any(|c| c.is_ascii_digit()) && !w.contains("version"))
                            .map(String::from)
                    {
                        found.push(format!("{name} {}", v.trim_start_matches("go")));
                    }
                }
                if found.is_empty() { String::new() } else { format!("\nRUNTIMES: {}", found.join(", ")) }
            })
            .await;
        line.clone()
    }

    /// Which of the ports a server may take (8000–8010) are already in use on this machine: a plan that starts a server on a taken one
    /// fails, and the answer is a plan that uses another.
    pub(crate) async fn ports_line(&self) -> String {
        let probes = (8000u16..=8010).map(|p| async move {
            let up =
                tokio::time::timeout(std::time::Duration::from_millis(200), tokio::net::TcpStream::connect(("127.0.0.1", p))).await.is_ok_and(|r| r.is_ok());
            up.then_some(p)
        });
        let taken: Vec<String> = futures_util::future::join_all(probes).await.into_iter().flatten().map(|p| p.to_string()).collect();
        if taken.is_empty() { String::new() } else { format!("\nPORTS IN USE (8000-8010): {}", taken.join(", ")) }
    }

    /// Everything stable about planning (rules, the whole tool catalogue, examples) is the system prompt, byte-identical from
    /// task to task so the provider's cache serves it; what changes — the shortlist of likely tools, the context, and for a
    /// re-plan the state of the plan and what went wrong — is the user message. The reply is constrained to the typed plan (or
    /// patch) JSON Schema, with the tools that exist as an enum.
    pub(crate) fn brief_request(
        &self,
        ctx: &Arc<TaskCtx>,
        ctx_text: &str,
        max_steps: u32,
        replan: Option<(&str, &str, &str)>,
        purpose: &str,
    ) -> GenerationRequest {
        let eco = &self.cfg.economy;
        // The system prompt and the schema are the provider's cached prefix: they list every native tool, whatever this task's scope,
        // so every task shares one cache line (one tool more or less in either is a full cache miss: measured 4.7x the cost of the call).
        // What differs — an MCP server's tools attached to this task, native tools outside its scope — is said in the request.
        let mut native: Vec<String> = self.tools.names().into_iter().filter(|n| dfae_mcp::server_of(n).is_none()).collect();
        native.sort();
        let mut extra: Vec<String> = self.tools.names().into_iter().filter(|n| dfae_mcp::server_of(n).is_some() && ctx.in_scope(n)).collect();
        extra.sort();
        let unavailable: Vec<&String> = native.iter().filter(|n| !ctx.in_scope(n)).collect();
        // with a provider that caches prompts and traffic that keeps the cache warm, the worked examples ride along too
        let cached = self.prefix_enabled();
        let system = prompts::brief_system(eco.plan_report, self.shell_environment(false), &self.tools.catalog_lines(&native), cached);
        let mut user = match replan {
            None => prompts::plan_request(ctx_text, max_steps),
            Some((state, problem, prefix)) => prompts::patch_request(ctx_text, state, problem, prefix, max_steps),
        };
        if let Some(b) = ctx.base_ctx.lock().brief.clone() {
            user.push_str(&format!("\nBRIEF (the system's reading of the request; where it differs, the request's own words win):\n{b}"));
        }
        if !extra.is_empty() {
            user.push_str(&format!("\nEXTRA TOOLS (this task only):\n{}", self.tools.catalog_lines(&extra)));
            // how those tools are used, per server: which to call for what, how their arguments are written, what went wrong before
            let mut servers: Vec<String> = ctx.mcp.lock().iter().cloned().collect();
            servers.sort();
            for s in servers {
                if let Some(skill) = self.known_skill(&s) {
                    let visible: Vec<String> = extra.iter().filter(|t| dfae_mcp::server_of(t) == Some(s.as_str())).cloned().collect();
                    user.push_str(&format!("\n{}", skill.for_planner(&visible)));
                }
            }
        }
        if !unavailable.is_empty() {
            user.push_str(&format!("\nNOT AVAILABLE IN THIS TASK: {}", unavailable.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
        }
        // where the whole output of each step will be: what a script computing over many records reads
        if !extra.is_empty() || native.iter().any(|n| n == "http_get") {
            user.push_str(&format!(
                "\nSTEP OUTPUT FILES: the whole output of a step that reads an outside service or the web is saved as {} (or .txt when it is not JSON), sN being the step's id.",
                crate::executor::step_output_pattern(&ctx.id)
            ));
        }
        let withdrawn = ctx.withdrawn.lock().clone();
        if !withdrawn.is_empty() {
            let list = withdrawn.iter().map(|(t, why)| format!("{t} ({why})")).collect::<Vec<_>>().join("; ");
            user.push_str(&format!("\nWITHDRAWN (failed the same way whatever they were asked; reach the information another way): {list}"));
        }
        // saved custom agents the plan may delegate to (none: nothing is said, nothing is paid); an agent itself delegates to no one
        if ctx.depth == 0 {
            let agents = self.profiles.snapshot();
            if !agents.is_empty() {
                let list =
                    agents.iter().map(|p| format!("{} ({}{})", p.name, p.description, if p.writes { ", writes" } else { "" })).collect::<Vec<_>>().join("; ");
                user.push_str(&format!("\nSAVED AGENTS: {list}"));
            }
        }
        let names: Vec<String> = native.iter().chain(extra.iter()).cloned().collect();
        let mut req = self.gen_request(Tier::Planner, &system, user, purpose);
        req.json = true;
        req.schema = Some(if replan.is_some() { crate::plandoc::patch_schema(&names) } else { crate::plandoc::plan_schema(&names, eco.plan_report) });
        req.schema_strict = true;
        req.cache = cached;
        // the plan thinks as hard as the request needs; the first re-plan thinks the same (it shares the plan's cache line: effort is
        // part of the cached prefix), a second one harder
        let chosen = ctx.planner_effort.lock().clone();
        if let Some(effort) = chosen {
            let rounds = ctx.planner_rounds.load(std::sync::atomic::Ordering::Relaxed);
            req.reasoning = if replan.is_some() && rounds >= 2 { self.cfg.planner.reasoning_hard.clone().or(Some(effort)) } else { Some(effort) };
        }
        req
    }

    /// Everything code can do for a freshly parsed plan before a model is asked again:
    /// fix arguments, admit harmless tools the selector missed, drop dangling dependencies,
    /// then validate (and, on the first attempt, check that a request to change something plans a change).
    /// Numbers computed from fetched data are computed by scripts (`planner::compute_with_scripts`), in every plan: the planner's, and a
    /// learnt plan replayed (seen: a replayed plan that still had its report typed by a model).
    async fn script_numbers(&self, ctx: &Arc<TaskCtx>, steps: &mut Vec<Step>) {
        // the shell may not be among the tools chosen for the request ("analyze my Linear workspace" reads as a lookup), but computing over
        // what was fetched needs it: it is admitted for that when this task may use it at all
        let mut allowed = ctx.allowed.lock().clone();
        let shell_admitted = !allowed.iter().any(|a| a == "shell") && self.tools.meta("shell").is_some() && ctx.in_scope("shell");
        if shell_admitted {
            allowed.push("shell".into());
        }
        let task = ctx.id.clone();
        let scripted = planner::compute_with_scripts(steps, &self.tools, &allowed, &|id| Self::output_file(&task, id, true));
        if shell_admitted && steps.iter().any(|s| s.tool.as_deref() == Some("shell")) {
            ctx.allowed.lock().push("shell".into());
        }
        if !scripted.is_empty() {
            self.emit(ctx, EventKind::Repaired { step_id: "plan".into(), note: scripted.join("; ") }).await;
        }
    }

    async fn finish_plan(&self, ctx: &Arc<TaskCtx>, mut steps: Vec<Step>, goal: &str, expect_effect: bool) -> Result<Vec<Step>, Vec<String>> {
        self.repair_plan_args(ctx, &mut steps, goal).await;
        self.admit_readonly_tools(ctx, &steps).await;
        self.script_numbers(ctx, &mut steps).await;
        let split = planner::split_multi_file_steps(&mut steps, self.policy.workspace());
        if !split.is_empty() {
            self.emit(ctx, EventKind::Repaired { step_id: "plan".into(), note: split.join("; ") }).await;
        }
        let mut dropped = planner::prune_unknown_deps(&mut steps);
        // what the planner forgot to order, code knows: a step that uses a file waits for the step that writes it
        let ordered = planner::infer_dependencies(&mut steps, &self.tools);
        if !ordered.is_empty() {
            self.emit(ctx, EventKind::Repaired { step_id: "plan".into(), note: format!("ordered steps the planner left parallel: {}", ordered.join("; ")) })
                .await;
        }
        dropped.dedup();
        if !dropped.is_empty() {
            self.emit(
                ctx,
                EventKind::Repaired { step_id: "plan".into(), note: format!("dropped dependencies on steps that do not exist: {}", dropped.join(", ")) },
            )
            .await;
        }
        let allowed = ctx.allowed.lock().clone();
        let remaining = self.remaining_budget(ctx).await;
        planner::validate_plan(&steps, &self.tools, &allowed, &remaining)?;
        if expect_effect {
            let member = ctx.rec.lock().await.team.as_ref().and_then(|t| t.link.as_ref()).is_some();
            // the decision model said whether the request asks for a change, and whether that change is only conditional
            let changes = !member && ctx.rec.lock().await.route.as_ref().map(|r| r.needs_tools && r.changes && !r.conditional).unwrap_or(false);
            if changes && let Some(p) = planner::missing_effect(&steps, &self.tools, &allowed) {
                return Err(vec![p]);
            }
        }
        Ok(steps)
    }

    /// A model that names a real, harmless tool the selector did not offer (it is read-only, needs no
    /// approval, and is inside this agent's scope) gets it, instead of a failed task and a repair call.
    pub(crate) async fn admit_readonly_tools(&self, ctx: &Arc<TaskCtx>, steps: &[Step]) {
        for s in steps.iter().filter(|s| s.kind == StepKind::Tool) {
            let Some(name) = s.tool.as_deref() else { continue };
            let Some(m) = self.tools.meta(name) else { continue };
            let harmless = !m.side_effects && !m.requires_approval && m.risk == Risk::Low && ctx.in_scope(name);
            let admitted = harmless && {
                let mut a = ctx.allowed.lock();
                let fresh = !a.iter().any(|x| x == name);
                if fresh {
                    a.push(name.to_string());
                }
                fresh
            };
            if admitted {
                self.emit(
                    ctx,
                    EventKind::Repaired { step_id: s.id.clone(), note: format!("'{name}' was not pre-selected, but it is read-only, so it is allowed") },
                )
                .await;
            }
        }
    }

    /// Evidence was judged insufficient: ask a model for the missing steps (once).
    async fn continue_plan(self: &Arc<Self>, ctx: &Arc<TaskCtx>, goal: &str) -> Result<bool, String> {
        let (replans, max, coordinator) = {
            let r = ctx.rec.lock().await;
            (r.usage.replans, r.budget.max_replans, r.team.as_ref().map(|t| t.link.is_none()).unwrap_or(false))
        };
        if replans >= max || coordinator {
            return Ok(false);
        }
        let mode = ctx.rec.lock().await.mode.unwrap_or(ExecMode::Assisted);
        let Some(tier) = self.planner_tier(mode) else { return Ok(false) };
        let added =
            self.replan(ctx, tier, goal, "the evidence collected so far does not show the request is fully accomplished; add the missing steps", None).await?;
        Ok(added)
    }

    // -------------------------------------------------------- finalize ----

    async fn finalize(self: &Arc<Self>, ctx: &Arc<TaskCtx>, outcome: Result<(), String>) {
        let cancelled = ctx.cancel.is_cancelled();
        // move remaining non-terminal steps out of "pending"
        {
            let mut r = ctx.rec.lock().await;
            if let Some(p) = r.plan.as_mut() {
                for s in &mut p.steps {
                    if !s.status.is_done() {
                        s.status = StepStatus::Cancelled;
                    }
                }
            }
        }
        let status = if cancelled {
            TaskStatus::Cancelled
        } else if outcome.is_err() {
            TaskStatus::Failed
        } else {
            TaskStatus::Completed
        };
        // the directories this task made are remembered with the request they were made for: a follow-up ("make its title bigger") finds
        // its project by that, and the next new request does not mistake it for a free place to build in
        let before = ctx.dirs_before.lock().clone();
        if status == TaskStatus::Completed
            && ctx.depth == 0
            && let Some(before) = before
        {
            let goal = ctx.rec.lock().await.goal.clone();
            for d in crate::workspace::top_dirs(self.policy.workspace()).into_iter().filter(|d| !before.contains(d)) {
                crate::workspace::record_origin(self.policy.workspace(), &d, &goal);
            }
        }
        if let Err(e) = &outcome {
            let mut r = ctx.rec.lock().await;
            r.error = Some(e.clone());
            if r.final_answer.is_none() {
                r.final_answer = Some(answer::templated_answer(&r, Some(e)));
            }
        }
        if cancelled {
            ctx.rec.lock().await.final_answer.get_or_insert_with(|| "Task cancelled.".into());
        }
        // coordinators: fold in what the team did (agents' modes, cache hits, the work they performed)
        let child_ids: Vec<String> = {
            let r = ctx.rec.lock().await;
            match &r.team {
                Some(t) if t.link.is_none() => t.children.iter().map(|c| c.task_id.clone()).collect(),
                _ => vec![],
            }
        };
        let mut team_steps_raw: Vec<u64> = Vec::new();
        let mut team_mode: Option<ExecMode> = None;
        for id in &child_ids {
            if let Ok(Some(c)) = self.store.get_task(id).await {
                team_mode = team_mode.max(c.mode);
                if let Some(p) = &c.plan {
                    team_steps_raw.extend(
                        p.steps.iter().filter(|s| s.status.is_done()).map(|s| tokens::estimate_tokens(s.output.as_deref().unwrap_or("")).min(4000) as u64),
                    );
                }
            }
        }
        {
            let mut r = ctx.rec.lock().await;
            if let Some(t) = r.team.as_mut().filter(|t| t.link.is_none()) {
                t.cache_hits = ctx.shared.get().map(|s| s.hits.load(std::sync::atomic::Ordering::SeqCst)).unwrap_or(0);
            }
            if !child_ids.is_empty() {
                r.mode = r.mode.max(team_mode);
            }
        }
        // token ledger: baseline for a naive tool-calling LLM agent. For a team the
        // baseline is ONE naive agent doing all of the work, not a sum of per-agent baselines.
        {
            let mut r = ctx.rec.lock().await;
            let mut raw: Vec<u64> = r
                .plan
                .as_ref()
                .map(|p| {
                    p.steps
                        .iter()
                        .filter(|s| s.status.is_done() && s.kind != StepKind::Agent)
                        .map(|s| tokens::estimate_tokens(s.output.as_deref().unwrap_or("")).min(4000) as u64)
                        .collect()
                })
                .unwrap_or_default();
            raw.extend(team_steps_raw);
            let b = naive_baseline_tokens(
                350,
                self.tools.full_schema_tokens() as u64,
                tokens::estimate_tokens(&r.goal) as u64,
                &raw,
                tokens::estimate_tokens(r.final_answer.as_deref().unwrap_or("")) as u64,
            );
            r.ledger.baseline_tokens = b;
        }
        // status transition (running → terminal)
        self.set_status(ctx, status).await;
        let snapshot = ctx.rec.lock().await.clone();
        self.learn(&snapshot).await;
        let summary = snapshot.ledger.summary();
        self.emit(ctx, EventKind::Ledger { summary }).await;
        self.emit(ctx, EventKind::Final { answer: snapshot.final_answer.clone().unwrap_or_default(), status }).await;
        self.persist(ctx).await;
    }

    /// Calibration, episodic memory, validated fact promotion, skill learning.
    /// `Lesson: for "<request>": <what went wrong> — what worked: <the steps that finished>`, from a task that had to revise
    /// its plan and then succeeded. Deterministic: it is built from what happened, not from what a model remembers of it.
    fn lesson_from(&self, rec: &TaskRecord) -> Option<String> {
        let problem = rec.problems.first()?;
        let plan = rec.plan.as_ref()?;
        let worked: Vec<String> = plan
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Succeeded)
            .map(|s| format!("{} {}", s.tool.as_deref().unwrap_or("think"), tokens::truncate_tokens(&s.description, 16)))
            .take(4)
            .collect();
        if worked.is_empty() {
            return None;
        }
        Some(format!(
            "Lesson: for \"{}\": {} — what worked: {}",
            tokens::truncate_tokens(&rec.goal, 20),
            tokens::truncate_tokens(problem.split(" Adapt the remaining plan").next().unwrap_or(problem), 50),
            worked.join("; ")
        ))
    }

    /// Put the routing questions to the planner model too and record how far the decision model agrees with it.
    async fn shadow_evaluate(&self, ctx: &Arc<TaskCtx>, state: &DecisionState, routing: &Routing) {
        use std::sync::atomic::Ordering::Relaxed;
        if !self.models.has(Tier::Planner) {
            return;
        }
        let user = crate::shadow::render(&dfae_decision::route_request(state.clone()));
        let mut req = self.gen_request(Tier::Planner, crate::shadow::SHADOW_SYSTEM, user, "shadow_eval");
        req.json = true;
        req.max_tokens = req.max_tokens.min(300);
        let Ok(theirs) = self.gen_json(ctx, Tier::Planner, req).await else { return };
        let (agree, total, diffs) = crate::shadow::compare(routing, &theirs);
        self.shadow[0].fetch_add(1, Relaxed);
        self.shadow[1].fetch_add(agree as u64, Relaxed);
        self.shadow[2].fetch_add(total as u64, Relaxed);
        if let Some(path) = &self.cfg.decision_log
            && let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path)
        {
            use std::io::Write;
            let request = if self.cfg.economy.redact_pii { dfae_core::safety::redact_pii(&state.request) } else { state.request.clone() };
            let _ = writeln!(f, "{}", crate::shadow::log_line(&ctx.id, &request, agree, total, &diffs));
        }
    }

    /// A replayed skill worked or did not: count it, and drop a skill that fails more than it works.
    async fn record_skill_outcome(&self, sid: &str, rec: &TaskRecord, success: bool) {
        let masked = skills::mask_request(&rec.goal, &skills::slot_values(&rec.goal, &rec.entities));
        if let Ok(found) = self.store.retrieve(MemoryQuery { text: masked, kinds: vec![MemoryKind::Procedural], limit: 5, session_id: None }).await
            && let Some(m) = found.into_iter().find(|m| m.item.id == sid)
            && let Some(mut skill) = m.item.metadata.get("skill").and_then(|v| serde_json::from_value::<skills::Skill>(v.clone()).ok())
        {
            if success {
                skill.successes += 1
            } else {
                skill.failures += 1
            }
            if skill.failures >= 2 && skill.failures > skill.successes {
                let _ = self.store.delete(sid).await;
            } else {
                let _ = self.store.update_metadata(sid, json!({"skill": skill})).await;
            }
        }
    }

    /// The user's next message judged the previous result (`negative`: "that's wrong", "try again"; `positive`). Only the
    /// user can say whether a result satisfied them, and the engine otherwise assumes it did: this corrects the
    /// calibration of the decisions behind it, the skill that produced it, and leaves a lesson.
    async fn apply_feedback(&self, ctx: &Arc<TaskCtx>, verdict: &str, said: &str, history: &[TaskRecord]) {
        let _ = ctx;
        let Some(prev) = history.iter().rev().find(|t| t.final_answer.is_some()) else { return };
        let good = verdict == "positive";
        if let Some(m) = prev.mode {
            let key = match m {
                ExecMode::Direct => "direct",
                ExecMode::Assisted => "assisted",
                ExecMode::Escalated => "escalated",
            };
            self.decider.record_outcome(DecisionKind::SelectMode, key, good);
        }
        if let Some(r) = &prev.route {
            self.decider.record_outcome(DecisionKind::RouteTask, &r.task_type, good);
        }
        if let Some(sid) = &prev.skill_id {
            // a replay the user rejected counts twice: the skill carries no judgement of its own
            self.record_skill_outcome(sid, prev, good).await;
            if !good {
                self.record_skill_outcome(sid, prev, false).await;
            }
        }
        if !good {
            let text = format!(
                "Lesson: the result for \"{}\" ({}) did not satisfy the user, who said: \"{}\"",
                tokens::truncate_tokens(&prev.goal, 20),
                tokens::truncate_tokens(prev.final_answer.as_deref().unwrap_or(""), 30),
                tokens::truncate_tokens(said, 25)
            );
            let mut it = MemoryItem::new(MemoryKind::Semantic, text, 0.8);
            it.metadata = json!({"source": "lesson", "task_id": prev.task_id, "feedback": "negative"});
            let _ = self.store.store(self.keep(it).await).await;
        }
        let _ = self.store.kv_set("calibration", self.decider.calibrator.snapshot()).await;
        self.export_decisions(prev, if good { "confirmed_by_user" } else { "rejected_by_user" });
    }

    /// What is kept for later is kept without personal data (`EconomyConfig::redact_pii`).
    async fn keep(&self, mut it: MemoryItem) -> MemoryItem {
        if self.cfg.economy.redact_pii {
            it.text = self.redact(&it.text).await;
            for e in &mut it.entities {
                e.text = dfae_core::safety::redact_pii(&e.text);
            }
        }
        it
    }

    /// Personal data out of a text: the rules (e-mail addresses, phone numbers, cards, IBANs), then — with a PII span model —
    /// person names and street addresses. A model that cannot be reached leaves the rules' result.
    pub(crate) async fn redact(&self, text: &str) -> String {
        let mut out = dfae_core::safety::redact_pii(text);
        if let Some(ner) = self.pii_ner.get()
            && let Ok(res) = ner.extract(ExtractionRequest { text: out.clone(), labels: vec!["person".into(), "street address".into()], threshold: 0.6 }).await
        {
            let mut spans: Vec<(String, &str)> = res
                .entities
                .iter()
                .filter(|e| e.text.chars().count() >= 2)
                .map(|e| (e.text.clone(), if e.label == "person" { "[NAME]" } else { "[ADDRESS]" }))
                .collect();
            // longest first, so "Anna Becker" goes before "Anna"
            spans.sort_by_key(|(t, _)| std::cmp::Reverse(t.len()));
            for (t, placeholder) in spans {
                out = out.replace(&t, placeholder);
            }
        }
        out
    }

    /// One JSON line per decision of a task, with what became of it (when a log file is configured).
    pub(crate) fn export_decisions(&self, rec: &TaskRecord, outcome: &str) {
        use std::io::Write;
        let Some(path) = &self.cfg.decision_log else { return };
        let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) else { return };
        for d in &rec.decisions {
            let goal = if self.cfg.economy.redact_pii { dfae_core::safety::redact_pii(&rec.goal) } else { rec.goal.clone() };
            let line = json!({
                "task_id": rec.task_id, "goal": goal, "kind": d.kind, "provider": d.provider, "answers": d.answers,
                "outcome": outcome, "status": rec.status, "mode": rec.mode, "ts": d.ts,
            });
            let _ = writeln!(f, "{line}");
        }
    }

    /// The memory write path: facts of a verified task, verified against its evidence, a newer value superseding an older one.
    async fn learn_facts(&self, rec: &TaskRecord) {
        let sources = crate::facts::sources(rec, 2500);
        let user = dfae_core::safety::wrap_untrusted("task", &tokens::truncate_tokens(&sources, 3000));
        let mut req = self.gen_request(Tier::Worker, crate::facts::FACTS_SYSTEM, user, "facts");
        req.json = true;
        req.schema = Some(crate::facts::schema());
        req.schema_strict = true;
        let (reply, calls) = self.models.generate_json(Tier::Worker, req).await;
        // the task has finished: its cost goes into the stored record, so the ledger stays the whole bill
        if !calls.is_empty()
            && let Ok(Some(mut stored)) = self.store.get_task(&rec.task_id).await
        {
            for c in &calls {
                stored.ledger.record(c.entry.clone());
            }
            let _ = self.store.put_task(&stored).await;
        }
        let Ok(reply) = reply else { return };
        for fact in crate::facts::verified(&reply, &sources) {
            // a fact whose value is personal data is not kept at all (a redacted value is no fact)
            if self.cfg.economy.redact_pii && dfae_core::safety::redact_pii(&fact.value) != fact.value {
                continue;
            }
            let text = fact.text();
            let same: Vec<ScoredMemory> = self
                .store
                .retrieve(MemoryQuery { text: text.clone(), kinds: vec![MemoryKind::Semantic], limit: 5, session_id: None })
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|m| {
                    let md = &m.item.metadata;
                    md["source"] == "fact" && md["kind"] == fact.kind.as_str() && md["subject"] == fact.subject.as_str() && md.get("superseded_by").is_none()
                })
                .collect();
            if same.iter().any(|m| m.item.metadata["value"] == fact.value.as_str()) {
                continue; // already known
            }
            let mut it = MemoryItem::new(MemoryKind::Semantic, text, 0.65);
            it.metadata = json!({"source": "fact", "kind": fact.kind, "subject": fact.subject, "value": fact.value, "task_id": rec.task_id});
            let new_id = it.id.clone();
            if self.store.store(self.keep(it).await).await.is_ok() {
                for old in same {
                    let mut md = old.item.metadata.clone();
                    md["superseded_by"] = json!(new_id);
                    let _ = self.store.update_metadata(&old.item.id, md).await;
                }
            }
        }
    }

    async fn learn(&self, rec: &TaskRecord) {
        let verified = rec.verification.as_ref().map(|v| v.status == VerificationStatus::Verified).unwrap_or(false);
        let success = rec.status == TaskStatus::Completed && rec.verification.as_ref().map(|v| v.status != VerificationStatus::Failed).unwrap_or(false);
        if rec.status == TaskStatus::Cancelled {
            return;
        }
        // 1. calibration: did the decisions the engine relied on hold up?
        let coordinator = rec.team.as_ref().map(|t| t.link.is_none()).unwrap_or(false);
        if coordinator {
            // the split itself is the decision that needs judging
            self.decider.record_outcome(DecisionKind::AssessDecomposition, "split", success);
        }
        if let (Some(m), false) = (rec.mode, coordinator) {
            let key = match m {
                ExecMode::Direct => "direct",
                ExecMode::Assisted => "assisted",
                ExecMode::Escalated => "escalated",
            };
            self.decider.record_outcome(DecisionKind::SelectMode, key, success);
        }
        if let Some(r) = &rec.route {
            self.decider.record_outcome(DecisionKind::RouteTask, &r.task_type, success);
        }
        let _ = self.store.kv_set("calibration", self.decider.calibrator.snapshot()).await;

        self.export_decisions(rec, if success { "completed" } else { "failed" });

        // 1b. the cost model learns what this task's model calls cost
        self.learn_costs(rec).await;

        // 2. episodic memory (failures are kept too: they are the most useful lessons)
        let answer = tokens::truncate_tokens(rec.final_answer.as_deref().unwrap_or(""), 60);
        let text = format!("{} → {} [{}]", rec.goal, answer, if success { "ok" } else { "failed" });
        let mut item = MemoryItem::new(MemoryKind::Episodic, text, if success { 0.5 } else { 0.7 });
        item.entities = rec.entities.clone();
        item.session_id = Some(rec.session_id.clone());
        item.metadata = json!({"task_id": rec.task_id, "success": success, "mode": rec.mode});
        let _ = self.store.store(self.keep(item).await).await;

        // 2b. reflection: a task that went wrong and then worked leaves a one-line lesson for requests like it
        if success && let Some(lesson) = self.lesson_from(rec) {
            let dup = self
                .store
                .retrieve(MemoryQuery { text: lesson.clone(), kinds: vec![MemoryKind::Semantic], limit: 1, session_id: None })
                .await
                .ok()
                .and_then(|r| r.into_iter().next())
                .map(|r| r.shape_similarity > 0.9)
                .unwrap_or(false);
            if !dup {
                let mut it = MemoryItem::new(MemoryKind::Semantic, lesson, 0.75);
                it.metadata = json!({"source": "lesson", "task_id": rec.task_id});
                let _ = self.store.store(self.keep(it).await).await;
            }
        }

        // 3. validated fact promotion: extractor output is only a candidate. It
        //    becomes semantic memory if the task was verified, the label is on
        //    the allowlist and the value was corroborated by tool evidence.
        if verified {
            let evidence: String = rec
                .plan
                .as_ref()
                .map(|p| p.steps.iter().filter(|s| s.kind == StepKind::Tool).filter_map(|s| s.output.clone()).collect::<Vec<_>>().join("\n"))
                .unwrap_or_default();
            for e in rec.entities.iter().filter(|e| matches!(e.label.as_str(), "server" | "database" | "repository") && e.score >= 0.6) {
                if evidence.contains(&e.text) {
                    let fact = format!("{}: {}", e.label, e.text);
                    let dup = self
                        .store
                        .retrieve(MemoryQuery { text: fact.clone(), kinds: vec![MemoryKind::Semantic], limit: 1, session_id: None })
                        .await
                        .ok()
                        .and_then(|r| r.into_iter().next())
                        .map(|r| r.shape_similarity > 0.95)
                        .unwrap_or(false);
                    if !dup {
                        let mut it = MemoryItem::new(MemoryKind::Semantic, fact, 0.6);
                        it.entities = vec![e.clone()];
                        it.metadata = json!({"source": "promoted-entity", "task_id": rec.task_id});
                        let _ = self.store.store(self.keep(it).await).await;
                    }
                }
            }
        }

        // 3a. lessons learn from their own use (cf. ACE's helpful/harmful counts): a lesson shown to a task that then went smoothly
        //     helped; one shown to a task that failed did not. One that hurts more than it helps is retired (no longer shown).
        let smooth = success && rec.usage.replans == 0;
        if smooth || !success {
            for r in rec.retrieved.iter().filter(|r| r.kind == "semantic") {
                let found = self
                    .store
                    .retrieve(MemoryQuery { text: r.preview.clone(), kinds: vec![MemoryKind::Semantic], limit: 3, session_id: None })
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .find(|m| m.item.id == r.id && m.item.metadata["source"] == "lesson");
                if let Some(m) = found {
                    let mut md = m.item.metadata.clone();
                    let key = if smooth { "helpful" } else { "harmful" };
                    md[key] = json!(md[key].as_u64().unwrap_or(0) + 1);
                    let _ = self.store.update_metadata(&m.item.id, md).await;
                }
            }
        }

        // 3b. durable facts for semantic memory: named by the worker model, kept only when the evidence states them word for word
        if verified && self.cfg.economy.facts && self.models.has(Tier::Worker) {
            self.learn_facts(rec).await;
        }

        // 4. skills: replay bookkeeping, or crystallise a new one
        if let Some(sid) = &rec.skill_id {
            self.record_skill_outcome(sid, rec, success).await;
        } else if verified
            && matches!(rec.mode, Some(ExecMode::Assisted) | Some(ExecMode::Escalated))
            && rec.usage.replans == 0
            // every step ran, and the reply says the request could not be done: that is no way to do it (seen: "no Linear access is
            // available", learnt, and replayed for the same request once the Linear server was there)
            && !rec.final_answer.as_deref().is_some_and(reports_failure)
            && let Some(plan) = &rec.plan
            && let Some(skill) = skills::crystallize(&rec.goal, &rec.entities, plan)
        {
            let mut it = MemoryItem::new(MemoryKind::Procedural, skill.masked_request.clone(), 0.8);
            it.metadata = json!({"skill": skill});
            let _ = self.store.store(self.keep(it).await).await;
        }
    }
}

#[allow(dead_code)]
fn _assert_send(_: &Decided<()>) {}

/// `NOW: 2026-11-28 (Saturday) 10:15 UTC`: what "today", "last week" and "older than two weeks" are relative to. A model that is not told
/// guesses from its training data (seen: "none of the issues created on 2026-11-05 is more than 14 days old", on 2026-11-28).
pub(crate) fn now_line(timezone: Option<&str>) -> String {
    let now = chrono::Utc::now();
    match timezone.and_then(|t| t.parse::<chrono_tz::Tz>().ok()) {
        Some(tz) => format!("NOW: {} ({})", now.with_timezone(&tz).format("%Y-%m-%d (%A) %H:%M"), tz.name()),
        None => format!("NOW: {} UTC", now.format("%Y-%m-%d (%A) %H:%M")),
    }
}

/// A reply that says the request was not done ("could not", "no access is available", "unable to"): its plan is not a way to do it.
pub(crate) fn reports_failure(answer: &str) -> bool {
    static FAILED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^\W*(?:failed|could not|couldn't|cannot|can't|unable to|not possible)|\b(?:could not (?:be )?(?:complete|retriev|access|find|determin)|no \w+ (?:access|data|credentials) (?:is|are|was|were) available|is not available|are not available|unable to (?:access|retrieve|complete))").unwrap()
    });
    FAILED.is_match(answer)
}

#[cfg(test)]
mod failure_tests {
    use super::reports_failure;

    #[test]
    fn a_reply_that_says_it_failed_is_recognised() {
        assert!(reports_failure("Failed: no Linear access is available — the evidence shows linear: not found"));
        assert!(reports_failure("The issue data could not be retrieved, so no table was written."));
        assert!(!reports_failure("Wrote reports/linear-stats.md: Shayan completed 25 issues, Keyhan 14."));
        assert!(!reports_failure("DEC-52 is In Review; it has no comments."));
    }
}
