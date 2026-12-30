//! Pluggable provider reading source trait and registry.

use std::collections::BTreeMap;
use std::sync::Arc;

use claudemonitor_core::models::{ProviderId, Reading};

use crate::claude::ClaudeCliSource;
use crate::cli_runner::CliRunner;
use crate::codex::CodexCliSource;
use crate::gemini::GeminiCliSource;

/// External usage adapter for a single provider.
///
/// Implementations must never panic across `fetch` or `default_model`; every
/// external failure is returned as a normalized [`Reading`] with a `FetchError`.
pub trait ReadingSource: Send + Sync {
    /// Return the provider this source reports for.
    fn provider(&self) -> ProviderId;

    /// Fetch the latest normalized usage reading for this provider.
    fn fetch(&self) -> Reading;

    /// Return the model name the provider's CLI uses by default, or `""` when unknown.
    fn default_model(&self) -> String;
}

/// Registry mapping each [`ProviderId`] to its plug-in [`ReadingSource`].
#[derive(Default)]
pub struct ProviderRegistry {
    sources: BTreeMap<ProviderId, Arc<dyn ReadingSource>>,
}

impl ProviderRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            sources: BTreeMap::new(),
        }
    }

    /// Create a registry populated with the built-in CLI sources
    /// sharing `cli_runner`'s per-provider locks.
    pub fn with_cli_runner(cli_runner: Arc<CliRunner>) -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(ClaudeCliSource::new(Arc::clone(&cli_runner))));
        registry.register(Arc::new(CodexCliSource::new(Arc::clone(&cli_runner))));
        registry.register(Arc::new(GeminiCliSource::new(cli_runner)));
        registry
    }

    /// Create a registry populated with the built-in CLI sources.
    pub fn with_defaults() -> Self {
        Self::with_cli_runner(Arc::new(CliRunner::new()))
    }

    /// Register or replace the source for its [`ProviderId`].
    pub fn register(&mut self, source: Arc<dyn ReadingSource>) {
        self.sources.insert(source.provider(), source);
    }

    /// Look up the source registered for `provider`.
    pub fn get(&self, provider: ProviderId) -> Option<Arc<dyn ReadingSource>> {
        self.sources.get(&provider).cloned()
    }

    /// Return all registered provider IDs in canonical display order.
    pub fn providers(&self) -> Vec<ProviderId> {
        self.sources.keys().copied().collect()
    }

    /// Iterate over all registered sources in canonical provider order.
    pub fn sources(&self) -> impl Iterator<Item = &Arc<dyn ReadingSource>> {
        self.sources.values()
    }

    /// Return the number of registered sources.
    pub fn len(&self) -> usize {
        self.sources.len()
    }

    /// Return true when no sources are registered.
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use claudemonitor_core::models::UsageWindow;
    use claudemonitor_core::time::ObservedAt;

    struct StubSource {
        provider: ProviderId,
        model: String,
        utilization: f64,
    }

    impl ReadingSource for StubSource {
        fn provider(&self) -> ProviderId {
            self.provider
        }

        fn fetch(&self) -> Reading {
            Reading {
                provider: self.provider,
                observed_at: ObservedAt(Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap()),
                five_hour: Some(UsageWindow {
                    utilization_pct: self.utilization,
                    resets_at: None,
                }),
                seven_day: None,
                error: None,
                status_code: Some(200),
                retry_after_seconds: None,
            }
        }

        fn default_model(&self) -> String {
            self.model.clone()
        }
    }

    #[test]
    fn registry_registers_and_fetches_in_canonical_order() {
        let mut registry = ProviderRegistry::new();
        assert!(registry.is_empty());

        registry.register(Arc::new(StubSource {
            provider: ProviderId::Codex,
            model: "gpt-5.4".to_string(),
            utilization: 15.0,
        }));
        registry.register(Arc::new(StubSource {
            provider: ProviderId::Claude,
            model: "claude-sonnet".to_string(),
            utilization: 42.0,
        }));

        assert_eq!(registry.len(), 2);
        assert_eq!(
            registry.providers(),
            vec![ProviderId::Claude, ProviderId::Codex]
        );

        let claude = registry.get(ProviderId::Claude).expect("claude registered");
        assert_eq!(claude.default_model(), "claude-sonnet");
        assert_eq!(claude.fetch().five_hour.unwrap().utilization_pct, 42.0);
        assert_eq!(registry.sources().count(), 2);
    }

    #[test]
    fn registry_replaces_existing_provider_source() {
        let mut registry = ProviderRegistry::new();
        registry.register(Arc::new(StubSource {
            provider: ProviderId::Claude,
            model: "old".to_string(),
            utilization: 10.0,
        }));
        registry.register(Arc::new(StubSource {
            provider: ProviderId::Claude,
            model: "new".to_string(),
            utilization: 80.0,
        }));

        assert_eq!(registry.len(), 1);
        assert_eq!(
            registry.get(ProviderId::Claude).unwrap().default_model(),
            "new"
        );
    }

    #[test]
    fn with_defaults_registers_every_builtin_provider() {
        let registry = ProviderRegistry::with_defaults();
        assert_eq!(registry.providers(), ProviderId::ALL);
    }
}
