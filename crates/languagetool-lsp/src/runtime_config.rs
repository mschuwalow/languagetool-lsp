use crate::config::{ProjectConfig, Settings};
use std::sync::Arc;

#[derive(Clone)]
pub struct RuntimeConfig {
    pub client_settings: Settings,
    pub project_config: ProjectConfig,
    /// `project_config` merged into `client_settings`; what checks actually
    /// use.
    pub effective_settings: Arc<Settings>,
    /// Bumped on every replacement, so a document's diagnostics cache
    /// can tell a check that ran under old settings apart from the
    /// current ones.
    pub settings_version: u64,
    /// Whether `client_settings` came from a valid value the client gave
    /// (`null` counts, as defaults) rather than the defaults installed at
    /// startup. Checking waits for this so a document isn't checked with
    /// the wrong language or rules first. Clients that only push settings
    /// start ready.
    pub settings_ready: bool,
}

impl RuntimeConfig {
    pub fn new(project_config: ProjectConfig, settings_ready: bool) -> Self {
        let client_settings = Settings::default();
        let effective_settings = Arc::new(project_config.merged_settings(&client_settings));
        Self {
            client_settings,
            project_config,
            effective_settings,
            settings_version: 0,
            settings_ready,
        }
    }

    pub fn with_new_settings(&self, client_settings: Settings) -> Self {
        let effective_settings = Arc::new(self.project_config.merged_settings(&client_settings));
        Self {
            client_settings,
            project_config: self.project_config.clone(),
            effective_settings,
            settings_version: self.settings_version + 1,
            settings_ready: true,
        }
    }

    pub fn with_new_project_config(&self, project_config: ProjectConfig) -> Self {
        let effective_settings = Arc::new(project_config.merged_settings(&self.client_settings));
        Self {
            client_settings: self.client_settings.clone(),
            project_config,
            effective_settings,
            settings_version: self.settings_version + 1,
            settings_ready: self.settings_ready,
        }
    }

    pub fn with_settings_ready(&self) -> Self {
        Self {
            settings_ready: true,
            ..self.clone()
        }
    }
}
