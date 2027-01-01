//! Model-callable `lifecycle` tool backed by `.ocr/lifecycle` state.

use crate::{Tool, ToolContext, ToolError};
use async_trait::async_trait;
use ocr_lifecycle::LifecycleRequest;
use serde_json::{json, Value};

/// Lifecycle workflow tool. All state changes go through `ocr-lifecycle`.
pub struct LifecycleTool;

#[async_trait]
impl Tool for LifecycleTool {
    fn name(&self) -> &'static str {
        "lifecycle"
    }

    fn description(&self) -> &'static str {
        "Durable lifecycle workflow for the current workspace, stored under .ocr/lifecycle. Actions:\n- start: begin a run (goal, optional title, target implemented|released|operated, autonomy).\n- status: show phase, tasks, criteria, evidence and findings.\n- plan: record brief, summary (both required before the Plan gate opens), criteria[] and tasks[] (string or {title, detail}); replace=true replaces the lists you pass and is refused when it would delete recorded work without supplying its replacement. Criteria — not tasks — gate `advance` out of Plan.\n- task: add (title) or update (id, status=todo|doing|done|skipped, detail; skipped requires a reason in detail).\n- criterion: add (text) or update (id, status=open|met, evidence; met requires evidence).\n- evidence: record a real check (name, status=pass|fail, kind=command|check|manual|review|release, command, exit_code, summary). Never record a check you did not run.\n- decision: record title, choice, rationale.\n- root_cause: record summary, reproduction, fix_plan during Debug.\n- finding: add (title, severity=blocker|major|minor|nit, detail) or update (id, status=open|resolved|accepted). Blocker/major findings cannot be accepted.\n- advance: move Plan->Build->Verify->Debug->Review->Release->Operate->Done when the gate passes; optional `to` for the natural next phase. Backward moves (to=debug|build|plan|verify|review) require a reason.\n- block: stop the run with a reason when only the user can answer.\nKeep state current: mark tasks doing/done as you work, record evidence after running checks, and only claim what actually happened."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["start", "status", "plan", "task", "criterion", "evidence", "decision", "root_cause", "finding", "advance", "block"],
                    "description": "Lifecycle action."
                },
                "goal": {"type": "string", "description": "Outcome to achieve (start)."},
                "title": {"type": "string", "description": "Run title (start), task title, decision title or finding title."},
                "target": {"type": "string", "enum": ["implemented", "released", "operated"], "description": "Definition of done (start; default released)."},
                "autonomy": {"type": "string", "description": "Autonomy mode (start; default autopilot)."},
                "brief": {"type": "string", "description": "Problem, users, constraints, non-goals (plan)."},
                "summary": {"type": "string", "description": "Approach/design summary (plan) or root cause summary (root_cause)."},
                "criteria": {"type": "array", "items": {"type": "string"}, "description": "Acceptance criteria to add (plan)."},
                "tasks": {
                    "type": "array",
                    "items": {
                        "oneOf": [
                            {"type": "string"},
                            {
                                "type": "object",
                                "properties": {"title": {"type": "string"}, "detail": {"type": "string"}},
                                "required": ["title"]
                            }
                        ]
                    },
                    "description": "Ordered tasks to add (plan)."
                },
                "replace": {"type": "boolean", "description": "Replace existing criteria/tasks when planning."},
                "id": {"type": "string", "description": "Existing task, criterion or finding id to update."},
                "status": {"type": "string", "description": "Item status (task: todo|doing|done|skipped; criterion: open|met; evidence: pass|fail; finding: open|resolved|accepted)."},
                "detail": {"type": "string", "description": "Task detail/skip reason or finding detail."},
                "text": {"type": "string", "description": "Criterion text to add/update."},
                "evidence": {"type": "string", "description": "Evidence reference when marking a criterion met."},
                "name": {"type": "string", "description": "Evidence check name."},
                "kind": {"type": "string", "enum": ["command", "check", "manual", "review", "release"], "description": "Evidence kind."},
                "command": {"type": "string", "description": "Exact command run for evidence."},
                "exit_code": {"type": "integer", "description": "Exit code for evidence."},
                "severity": {"type": "string", "enum": ["blocker", "major", "minor", "nit"], "description": "Finding severity."},
                "choice": {"type": "string", "description": "Chosen option for a decision."},
                "rationale": {"type": "string", "description": "Why the decision was made."},
                "reproduction": {"type": "string", "description": "Exact reproduction steps or failing test (root_cause)."},
                "fix_plan": {"type": "string", "description": "What Build should change, including a regression test (root_cause)."},
                "reason": {"type": "string", "description": "Reason for advance/backward move/block."},
                "to": {"type": "string", "description": "Explicit target phase for advance."}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn permission_target(&self, args: &Value) -> String {
        args.get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<String, ToolError> {
        let req: LifecycleRequest = serde_json::from_value(args)
            .map_err(|e| ToolError::Invalid(format!("invalid lifecycle arguments: {e}")))?;
        ctx.lifecycle()
            .apply(req)
            .map_err(|e| ToolError::Failed(e.to_string()))
    }
}
