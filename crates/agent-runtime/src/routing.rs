//! Model routing and cloud data-egress approval. Routing is driven by the data
//! classification through `agent_core::choose_route`: Confidential/Restricted (and
//! unknown) data is local-only; cloud is eligible only for Public/Internal data and
//! only when no local provider is configured.
//!
//! Selecting a cloud provider does not by itself authorize transmission. The first
//! cloud request for a task produces an `EgressCard` describing the provider, model,
//! data classification, and the categories of task data that would be sent; the user
//! must approve it. The grant is scoped to the current task (this router instance).

use std::collections::HashSet;

use agent_core::{Classification, ModelProvider, ProviderKind, RouteDecision, choose_route};
use serde::Serialize;

/// One configured model provider the router may select.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    pub id: String,
    pub kind: ProviderKind,
    pub model_id: String,
}

impl ProviderConfig {
    pub fn local(id: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: ProviderKind::Local,
            model_id: model_id.into(),
        }
    }

    pub fn cloud(id: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: ProviderKind::Cloud,
            model_id: model_id.into(),
        }
    }
}

/// What a cloud request would transmit, shown to the user before the first send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EgressCard {
    pub provider_id: String,
    pub model_id: String,
    pub classification: Classification,
    pub data_categories: Vec<String>,
}

/// The routing decision for one model request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteOutcome {
    /// Use this local provider; no egress approval is required.
    Local { provider_id: String },
    /// A cloud provider is selected and egress was already approved for this task.
    CloudApproved { provider_id: String },
    /// A cloud provider is selected but egress must be approved first.
    NeedsEgressApproval { card: EgressCard },
    /// No eligible provider (e.g. sensitive data with no local provider).
    Denied { reason: String },
}

/// Routes model requests by data classification and tracks task-scoped cloud grants.
#[derive(Debug, Clone, Default)]
pub struct ModelRouter {
    providers: Vec<ProviderConfig>,
    egress_granted: HashSet<String>,
}

impl ModelRouter {
    pub fn new(providers: Vec<ProviderConfig>) -> Self {
        Self {
            providers,
            egress_granted: HashSet::new(),
        }
    }

    /// Decide where a request carrying `classification` data should run. `data_categories`
    /// names what would be transmitted on a cloud route, for the approval card.
    pub fn plan(&self, classification: Classification, data_categories: &[String]) -> RouteOutcome {
        let core: Vec<ModelProvider> = self
            .providers
            .iter()
            .map(|p| ModelProvider::new(&p.id, p.kind))
            .collect();

        match choose_route(Some(classification), &core) {
            RouteDecision::Denied(reason) => RouteOutcome::Denied { reason },
            RouteDecision::Selected(id) => {
                let provider = self
                    .providers
                    .iter()
                    .find(|p| p.id == id)
                    .expect("choose_route returned a configured provider id");
                match provider.kind {
                    ProviderKind::Local => RouteOutcome::Local { provider_id: id },
                    ProviderKind::Cloud if self.egress_granted.contains(&id) => {
                        RouteOutcome::CloudApproved { provider_id: id }
                    }
                    ProviderKind::Cloud => RouteOutcome::NeedsEgressApproval {
                        card: EgressCard {
                            provider_id: provider.id.clone(),
                            model_id: provider.model_id.clone(),
                            classification,
                            data_categories: data_categories.to_vec(),
                        },
                    },
                }
            }
        }
    }

    /// Record a task-scoped grant to transmit to a cloud provider. Applies only to
    /// this router (this task); a new task starts with no grants.
    pub fn grant_egress(&mut self, provider_id: impl Into<String>) {
        self.egress_granted.insert(provider_id.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn categories() -> Vec<String> {
        vec!["source_code_excerpts".into(), "terminal_output".into()]
    }

    #[test]
    fn restricted_data_routes_local_even_with_cloud_present() {
        let router = ModelRouter::new(vec![
            ProviderConfig::cloud("openai", "gpt-x"),
            ProviderConfig::local("qwen", "qwen3.6"),
        ]);
        assert_eq!(
            router.plan(Classification::Restricted, &categories()),
            RouteOutcome::Local {
                provider_id: "qwen".into()
            }
        );
    }

    #[test]
    fn sensitive_data_with_no_local_provider_is_denied() {
        let router = ModelRouter::new(vec![ProviderConfig::cloud("openai", "gpt-x")]);
        assert!(matches!(
            router.plan(Classification::Confidential, &categories()),
            RouteOutcome::Denied { .. }
        ));
    }

    #[test]
    fn public_data_on_cloud_needs_egress_then_is_approved() {
        let mut router = ModelRouter::new(vec![ProviderConfig::cloud("openai", "gpt-x")]);

        let outcome = router.plan(Classification::Public, &categories());
        match outcome {
            RouteOutcome::NeedsEgressApproval { card } => {
                assert_eq!(card.provider_id, "openai");
                assert_eq!(card.model_id, "gpt-x");
                assert_eq!(card.classification, Classification::Public);
                assert_eq!(card.data_categories, categories());
            }
            other => panic!("expected NeedsEgressApproval, got {other:?}"),
        }

        router.grant_egress("openai");
        assert_eq!(
            router.plan(Classification::Public, &categories()),
            RouteOutcome::CloudApproved {
                provider_id: "openai".into()
            }
        );
    }

    #[test]
    fn local_route_never_requires_egress() {
        let router = ModelRouter::new(vec![
            ProviderConfig::local("qwen", "qwen3.6"),
            ProviderConfig::cloud("openai", "gpt-x"),
        ]);
        assert_eq!(
            router.plan(Classification::Internal, &categories()),
            RouteOutcome::Local {
                provider_id: "qwen".into()
            }
        );
    }
}
