use super::*;
use crate::sandboxing::SandboxPermissions;
use chaos_ipc::protocol::GranularApprovalConfig;
use chaos_ipc::protocol::NetworkAccess;
use chaos_ipc::protocol::SandboxPolicy;
use pretty_assertions::assert_eq;
use rama::futures;

struct DummyApprovableTool;

impl Approvable<()> for DummyApprovableTool {
    type ApprovalKey = ();

    fn approval_keys(&self, _req: &()) -> Vec<Self::ApprovalKey> {
        vec![()]
    }

    fn start_approval_async<'a>(
        &'a mut self,
        _req: &'a (),
        _ctx: ApprovalCtx<'a>,
    ) -> futures::future::BoxFuture<'a, ReviewDecision> {
        Box::pin(async { ReviewDecision::Approved })
    }
}

#[test]
fn external_sandbox_skips_exec_approval_on_request() {
    let sandbox_policy = SandboxPolicy::ExternalSandbox {
        network_access: NetworkAccess::Restricted,
    };
    assert_eq!(
        default_exec_approval_requirement(
            ApprovalPolicy::Interactive,
            &VfsPolicy::from(&sandbox_policy),
        ),
        ExecApprovalRequirement::Skip {
            bypass_sandbox: false,
            proposed_execpolicy_amendment: None,
        }
    );
}

#[test]
fn restricted_sandbox_requires_exec_approval_on_request() {
    let sandbox_policy = SandboxPolicy::new_read_only_policy();
    assert_eq!(
        default_exec_approval_requirement(
            ApprovalPolicy::Interactive,
            &VfsPolicy::from(&sandbox_policy)
        ),
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: None,
        }
    );
}

#[test]
fn default_exec_approval_requirement_rejects_sandbox_prompt_when_granular_disables_it() {
    let policy = ApprovalPolicy::Granular(GranularApprovalConfig {
        sandbox_approval: false,
        rules: true,
        request_permissions: true,
        mcp_elicitations: true,
    });

    let sandbox_policy = SandboxPolicy::new_read_only_policy();
    let requirement = default_exec_approval_requirement(policy, &VfsPolicy::from(&sandbox_policy));

    assert_eq!(
        requirement,
        ExecApprovalRequirement::Forbidden {
            reason: "approval policy disallowed sandbox approval prompt".to_string(),
        }
    );
}

#[test]
fn default_exec_approval_requirement_keeps_prompt_when_granular_allows_sandbox_approval() {
    let policy = ApprovalPolicy::Granular(GranularApprovalConfig {
        sandbox_approval: true,
        rules: false,
        request_permissions: true,
        mcp_elicitations: false,
    });

    let sandbox_policy = SandboxPolicy::new_read_only_policy();
    let requirement = default_exec_approval_requirement(policy, &VfsPolicy::from(&sandbox_policy));

    assert_eq!(
        requirement,
        ExecApprovalRequirement::NeedsApproval {
            reason: None,
            proposed_execpolicy_amendment: None,
        }
    );
}

#[test]
fn additional_permissions_allow_bypass_sandbox_first_attempt_when_execpolicy_skips() {
    assert_eq!(
        sandbox_override_for_first_attempt(
            SandboxPermissions::WithAdditionalPermissions,
            &ExecApprovalRequirement::Skip {
                bypass_sandbox: true,
                proposed_execpolicy_amendment: None,
            },
        ),
        SandboxOverride::BypassSandboxFirstAttempt
    );
}

#[test]
fn explicit_escalation_bypasses_sandbox_on_first_attempt() {
    assert_eq!(
        sandbox_override_for_first_attempt(
            SandboxPermissions::RequireEscalated,
            &ExecApprovalRequirement::Skip {
                bypass_sandbox: false,
                proposed_execpolicy_amendment: None,
            },
        ),
        SandboxOverride::BypassSandboxFirstAttempt
    );
}

#[test]
fn interactive_policy_does_not_prompt_for_no_sandbox_retry_after_denial() {
    let tool = DummyApprovableTool;

    assert!(!tool.wants_no_sandbox_approval(ApprovalPolicy::Interactive));
}

#[cfg(target_os = "freebsd")]
#[test]
fn procctl_only_requires_sandbox_approval_even_for_otherwise_safe_commands() {
    use std::assert_matches;
    let granular = |sandbox_approval| {
        ApprovalPolicy::Granular(GranularApprovalConfig {
            sandbox_approval,
            rules: true,
            request_permissions: true,
            mcp_elicitations: true,
        })
    };
    let safe = ExecApprovalRequirement::Skip {
        bypass_sandbox: false,
        proposed_execpolicy_amendment: None,
    };
    for policy in [ApprovalPolicy::Headless, granular(false)] {
        assert_matches!(
            safe.clone().for_procctl_only(policy),
            ExecApprovalRequirement::Forbidden { .. }
        );
    }
    let forbidden = ExecApprovalRequirement::Forbidden {
        reason: "rule".into(),
    };
    for policy in [
        ApprovalPolicy::Interactive,
        ApprovalPolicy::Supervised,
        granular(true),
    ] {
        assert_matches!(
            safe.clone().for_procctl_only(policy),
            ExecApprovalRequirement::NeedsApproval {
                reason: Some(_),
                ..
            }
        );
        assert_eq!(forbidden.clone().for_procctl_only(policy), forbidden);
    }
}
