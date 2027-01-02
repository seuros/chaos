use crate::config_loader::NetworkConstraints;
use chaos_ipc::permissions::VfsPolicy;
use chaos_ipc::permissions::VfsPolicyKind;
use chaos_pf::BlockedRequestObserver;
use chaos_pf::ConfigReloader;
use chaos_pf::ConfigState;
use chaos_pf::NetworkDecision;
use chaos_pf::NetworkPolicyDecider;
use chaos_pf::NetworkProxy;
use chaos_pf::NetworkProxyAuditMetadata;
use chaos_pf::NetworkProxyConfig;
use chaos_pf::NetworkProxyConstraints;
use chaos_pf::NetworkProxyHandle;
use chaos_pf::NetworkProxyState;
use chaos_pf::build_config_state;
use chaos_pf::host_and_port_from_network_addr;
use chaos_pf::normalize_host;
use chaos_pf::validate_policy_against_constraints;
use chaos_selinux::Policy;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkProxySpec {
    config: NetworkProxyConfig,
    constraints: NetworkProxyConstraints,
    hard_deny_allowlist_misses: bool,
}

pub struct StartedNetworkProxy {
    proxy: NetworkProxy,
    _handle: NetworkProxyHandle,
}

impl StartedNetworkProxy {
    fn new(proxy: NetworkProxy, handle: NetworkProxyHandle) -> Self {
        Self {
            proxy,
            _handle: handle,
        }
    }

    pub fn proxy(&self) -> NetworkProxy {
        self.proxy.clone()
    }
}

#[derive(Clone)]
struct StaticNetworkProxyReloader {
    state: ConfigState,
}

impl StaticNetworkProxyReloader {
    fn new(state: ConfigState) -> Self {
        Self { state }
    }
}

impl ConfigReloader for StaticNetworkProxyReloader {
    fn maybe_reload(
        &self,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Option<ConfigState>>> + Send + '_>> {
        Box::pin(async { Ok(None) })
    }

    fn reload_now(&self) -> Pin<Box<dyn Future<Output = anyhow::Result<ConfigState>> + Send + '_>> {
        let state = self.state.clone();
        Box::pin(async move { Ok(state) })
    }

    fn source_label(&self) -> String {
        "StaticNetworkProxyReloader".to_string()
    }
}

impl NetworkProxySpec {
    /// Stable effective policy material for private, in-memory identity hashing.
    pub fn policy_snapshot(&self) -> serde_json::Value {
        let c = &self.constraints;
        serde_json::json!({
            "config": self.config,
            "hard_deny": self.hard_deny_allowlist_misses,
            "constraints": {
                "enabled": c.enabled, "mode": c.mode,
                "allow_upstream_proxy": c.allow_upstream_proxy,
                "non_loopback_proxy": c.dangerously_allow_non_loopback_proxy,
                "all_unix_sockets": c.dangerously_allow_all_unix_sockets,
                "allowed_domains": c.allowed_domains, "denied_domains": c.denied_domains,
                "allowlist_expansion": c.allowlist_expansion_enabled,
                "denylist_expansion": c.denylist_expansion_enabled,
                "unix_sockets": c.allow_unix_sockets, "local_binding": c.allow_local_binding,
            },
        })
    }

    pub(crate) fn enabled(&self) -> bool {
        self.config.network.enabled
    }

    pub fn proxy_host_and_port(&self) -> String {
        host_and_port_from_network_addr(&self.config.network.proxy_url, /*default_port*/ 3128)
    }

    pub fn socks_enabled(&self) -> bool {
        self.config.network.enable_socks5
    }

    pub(crate) fn from_config_and_constraints(
        config: NetworkProxyConfig,
        requirements: Option<NetworkConstraints>,
        vfs_policy: &VfsPolicy,
    ) -> std::io::Result<Self> {
        let hard_deny_allowlist_misses = requirements
            .as_ref()
            .is_some_and(Self::managed_allowed_domains_only);
        let (config, constraints) = if let Some(requirements) = requirements {
            Self::apply_requirements(
                config,
                &requirements,
                vfs_policy,
                hard_deny_allowlist_misses,
            )
        } else {
            (config, NetworkProxyConstraints::default())
        };
        Self::validate(&config, &constraints)?;
        Ok(Self {
            config,
            constraints,
            hard_deny_allowlist_misses,
        })
    }

    pub async fn start_proxy(
        &self,
        vfs_policy: &VfsPolicy,
        policy_decider: Option<Arc<dyn NetworkPolicyDecider>>,
        blocked_request_observer: Option<Arc<dyn BlockedRequestObserver>>,
        enable_network_approval_flow: bool,
        audit_metadata: NetworkProxyAuditMetadata,
    ) -> std::io::Result<StartedNetworkProxy> {
        let state = self.build_state_with_audit_metadata(audit_metadata)?;
        let mut builder = NetworkProxy::builder().state(Arc::new(state));
        if enable_network_approval_flow
            && !self.hard_deny_allowlist_misses
            && matches!(vfs_policy.kind, VfsPolicyKind::Restricted)
        {
            builder = match policy_decider {
                Some(policy_decider) => builder.policy_decider_arc(policy_decider),
                None => builder.policy_decider(|_request| async {
                    // In restricted sandbox modes, allowlist misses should ask for
                    // explicit network approval instead of hard-denying.
                    NetworkDecision::ask("not_allowed")
                }),
            };
        }
        if let Some(blocked_request_observer) = blocked_request_observer {
            builder = builder.blocked_request_observer_arc(blocked_request_observer);
        }
        let proxy = builder.build().await.map_err(|err| {
            std::io::Error::other(format!("failed to build network proxy: {err}"))
        })?;
        let handle = proxy
            .run()
            .await
            .map_err(|err| std::io::Error::other(format!("failed to run network proxy: {err}")))?;
        Ok(StartedNetworkProxy::new(proxy, handle))
    }

    pub(crate) fn with_exec_policy_network_rules(
        &self,
        exec_policy: &Policy,
    ) -> std::io::Result<Self> {
        let mut spec = self.clone();
        apply_exec_policy_network_rules(&mut spec.config, exec_policy);
        Self::validate(&spec.config, &spec.constraints)?;
        Ok(spec)
    }

    fn build_state_with_audit_metadata(
        &self,
        audit_metadata: NetworkProxyAuditMetadata,
    ) -> std::io::Result<NetworkProxyState> {
        let state =
            build_config_state(self.config.clone(), self.constraints.clone()).map_err(|err| {
                std::io::Error::other(format!("failed to build network proxy state: {err}"))
            })?;
        let reloader = Arc::new(StaticNetworkProxyReloader::new(state.clone()));
        Ok(NetworkProxyState::with_reloader_and_audit_metadata(
            state,
            reloader,
            audit_metadata,
        ))
    }

    fn apply_requirements(
        mut config: NetworkProxyConfig,
        requirements: &NetworkConstraints,
        vfs_policy: &VfsPolicy,
        hard_deny_allowlist_misses: bool,
    ) -> (NetworkProxyConfig, NetworkProxyConstraints) {
        let mut constraints = NetworkProxyConstraints::default();
        let allowlist_expansion_enabled =
            Self::allowlist_expansion_enabled(vfs_policy, hard_deny_allowlist_misses);
        let denylist_expansion_enabled = Self::denylist_expansion_enabled(vfs_policy);

        if let Some(enabled) = requirements.enabled {
            config.network.enabled = enabled;
            constraints.enabled = Some(enabled);
        }
        if let Some(http_port) = requirements.http_port {
            config.network.proxy_url = format!("http://127.0.0.1:{http_port}");
        }
        if let Some(socks_port) = requirements.socks_port {
            config.network.socks_url = format!("http://127.0.0.1:{socks_port}");
        }
        if let Some(allow_upstream_proxy) = requirements.allow_upstream_proxy {
            config.network.allow_upstream_proxy = allow_upstream_proxy;
            constraints.allow_upstream_proxy = Some(allow_upstream_proxy);
        }
        if let Some(dangerously_allow_non_loopback_proxy) =
            requirements.dangerously_allow_non_loopback_proxy
        {
            config.network.dangerously_allow_non_loopback_proxy =
                dangerously_allow_non_loopback_proxy;
            constraints.dangerously_allow_non_loopback_proxy =
                Some(dangerously_allow_non_loopback_proxy);
        }
        if let Some(dangerously_allow_all_unix_sockets) =
            requirements.dangerously_allow_all_unix_sockets
        {
            config.network.dangerously_allow_all_unix_sockets = dangerously_allow_all_unix_sockets;
            constraints.dangerously_allow_all_unix_sockets =
                Some(dangerously_allow_all_unix_sockets);
        }
        let managed_allowed_domains = if hard_deny_allowlist_misses {
            Some(requirements.allowed_domains.clone().unwrap_or_default())
        } else {
            requirements.allowed_domains.clone()
        };
        if let Some(allowed_domains) = managed_allowed_domains {
            // Managed requirements seed the baseline allowlist. User additions
            // can extend that baseline unless managed-only mode pins the
            // effective allowlist to the managed set.
            config.network.allowed_domains = Self::seeded_domain_list(
                &allowed_domains,
                &config.network.allowed_domains,
                allowlist_expansion_enabled,
            );
            constraints.allowed_domains = Some(allowed_domains);
            constraints.allowlist_expansion_enabled = Some(allowlist_expansion_enabled);
        }
        if let Some(denied_domains) = requirements.denied_domains.clone() {
            config.network.denied_domains = Self::seeded_domain_list(
                &denied_domains,
                &config.network.denied_domains,
                denylist_expansion_enabled,
            );
            constraints.denied_domains = Some(denied_domains);
            constraints.denylist_expansion_enabled = Some(denylist_expansion_enabled);
        }
        if let Some(allow_unix_sockets) = requirements.allow_unix_sockets.clone() {
            config.network.allow_unix_sockets = allow_unix_sockets.clone();
            constraints.allow_unix_sockets = Some(allow_unix_sockets);
        }
        if let Some(allow_local_binding) = requirements.allow_local_binding {
            config.network.allow_local_binding = allow_local_binding;
            constraints.allow_local_binding = Some(allow_local_binding);
        }

        (config, constraints)
    }

    fn allowlist_expansion_enabled(
        vfs_policy: &VfsPolicy,
        hard_deny_allowlist_misses: bool,
    ) -> bool {
        matches!(vfs_policy.kind, VfsPolicyKind::Restricted) && !hard_deny_allowlist_misses
    }

    fn managed_allowed_domains_only(requirements: &NetworkConstraints) -> bool {
        requirements.managed_allowed_domains_only.unwrap_or(false)
    }

    fn denylist_expansion_enabled(vfs_policy: &VfsPolicy) -> bool {
        matches!(vfs_policy.kind, VfsPolicyKind::Restricted)
    }

    fn validate(
        config: &NetworkProxyConfig,
        constraints: &NetworkProxyConstraints,
    ) -> std::io::Result<()> {
        validate_policy_against_constraints(config, constraints).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("network proxy constraints are invalid: {err}"),
            )
        })
    }

    fn seeded_domain_list(
        managed: &[String],
        user_entries: &[String],
        expansion_enabled: bool,
    ) -> Vec<String> {
        if expansion_enabled {
            Self::merge_domain_lists(managed.to_vec(), user_entries)
        } else {
            managed.to_vec()
        }
    }

    fn merge_domain_lists(mut managed: Vec<String>, user_entries: &[String]) -> Vec<String> {
        for entry in user_entries {
            if !managed
                .iter()
                .any(|managed_entry| managed_entry.eq_ignore_ascii_case(entry))
            {
                managed.push(entry.clone());
            }
        }
        managed
    }
}

fn apply_exec_policy_network_rules(config: &mut NetworkProxyConfig, exec_policy: &Policy) {
    let (allowed_domains, denied_domains) = exec_policy.compiled_network_domains();
    upsert_network_domains(
        &mut config.network.allowed_domains,
        &mut config.network.denied_domains,
        allowed_domains,
    );
    upsert_network_domains(
        &mut config.network.denied_domains,
        &mut config.network.allowed_domains,
        denied_domains,
    );
}

fn upsert_network_domains(
    target: &mut Vec<String>,
    opposite: &mut Vec<String>,
    hosts: Vec<String>,
) {
    let mut incoming = HashSet::new();
    let mut deduped_hosts = Vec::new();
    for host in hosts {
        if incoming.insert(host.clone()) {
            deduped_hosts.push(host);
        }
    }
    if incoming.is_empty() {
        return;
    }

    opposite.retain(|entry| !incoming.contains(&normalize_host(entry)));
    target.retain(|entry| !incoming.contains(&normalize_host(entry)));
    target.extend(deduped_hosts);
}

#[cfg(test)]
mod tests;
