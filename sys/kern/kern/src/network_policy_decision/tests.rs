use super::*;
use chaos_ipc::approvals::NetworkPolicyAmendment;
use chaos_ipc::approvals::NetworkPolicyRuleAction;
use chaos_pf::BlockedRequest;
use chaos_pf::NetworkProtocol;
use pretty_assertions::assert_eq;

#[test]
fn network_approval_context_requires_ask_from_decider() {
    let mut payload = NetworkPolicyDecisionPayload {
        decision: NetworkPolicyDecision::Deny,
        source: NetworkDecisionSource::Decider,
        protocol: Some(NetworkApprovalProtocol::Https),
        host: Some("example.com".to_string()),
        reason: Some("not_allowed".to_string()),
        port: Some(443),
    };

    assert_eq!(network_approval_context_from_payload(&payload), None);

    payload.decision = NetworkPolicyDecision::Ask;
    payload.source = NetworkDecisionSource::ModeGuard;
    assert_eq!(network_approval_context_from_payload(&payload), None);
}

#[test]
fn network_approval_context_preserves_proxy_protocols() {
    for (proxy, protocol, port) in [
        (NetworkProtocol::Http, NetworkApprovalProtocol::Http, 80),
        (NetworkProtocol::Https, NetworkApprovalProtocol::Https, 443),
        (
            NetworkProtocol::Socks5Tcp,
            NetworkApprovalProtocol::Socks5Tcp,
            443,
        ),
        (
            NetworkProtocol::Socks5Udp,
            NetworkApprovalProtocol::Socks5Udp,
            443,
        ),
    ] {
        let payload = serde_json::from_value(serde_json::json!({
            "decision": "ask",
            "source": "decider",
            "protocol": proxy.as_policy_protocol(),
            "host": "example.com",
            "reason": "not_allowed",
            "port": port
        }))
        .expect("proxy decision should deserialize");
        assert_eq!(
            network_approval_context_from_payload(&payload),
            Some(NetworkApprovalContext {
                host: "example.com".to_string(),
                protocol,
            })
        );
    }
}

#[test]
fn execpolicy_network_rule_amendment_maps_protocol_action_and_justification() {
    for (protocol, action, rule_protocol, decision, justification) in [
        (
            NetworkApprovalProtocol::Https,
            NetworkPolicyRuleAction::Allow,
            ExecPolicyNetworkRuleProtocol::Https,
            ExecPolicyDecision::Allow,
            "Allow https access to example.com",
        ),
        (
            NetworkApprovalProtocol::Socks5Udp,
            NetworkPolicyRuleAction::Deny,
            ExecPolicyNetworkRuleProtocol::Socks5Udp,
            ExecPolicyDecision::Forbidden,
            "Deny socks5_udp access to example.com",
        ),
    ] {
        let amendment = NetworkPolicyAmendment {
            action,
            host: "example.com".to_string(),
        };
        let context = NetworkApprovalContext {
            host: amendment.host.clone(),
            protocol,
        };
        assert_eq!(
            execpolicy_network_rule_amendment(&amendment, &context, &context.host),
            ExecPolicyNetworkRuleAmendment {
                protocol: rule_protocol,
                decision,
                justification: justification.to_string(),
            }
        );
    }
}

#[test]
fn denied_network_policy_message_requires_deny_decision() {
    let blocked = BlockedRequest {
        host: "example.com".to_string(),
        reason: "not_allowed".to_string(),
        client: None,
        method: Some("GET".to_string()),
        mode: None,
        protocol: "http".to_string(),
        decision: Some("ask".to_string()),
        source: Some("decider".to_string()),
        port: Some(80),
        timestamp: 0,
    };
    assert_eq!(denied_network_policy_message(&blocked), None);
}

#[test]
fn denied_network_policy_message_for_denylist_block_is_explicit() {
    let blocked = BlockedRequest {
        host: "example.com".to_string(),
        reason: "denied".to_string(),
        client: None,
        method: Some("GET".to_string()),
        mode: None,
        protocol: "http".to_string(),
        decision: Some("deny".to_string()),
        source: Some("baseline_policy".to_string()),
        port: Some(80),
        timestamp: 0,
    };
    assert_eq!(
            denied_network_policy_message(&blocked),
            Some(
                "Network access to \"example.com\" was blocked: domain is explicitly denied by policy and cannot be approved from this prompt.".to_string()
            )
        );
}
