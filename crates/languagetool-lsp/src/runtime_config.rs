use crate::config::{ProjectConfig, Settings};
use std::sync::Arc;

#[derive(Clone)]
pub struct RuntimeConfig {
    pub settings: Settings,
    pub project_config: ProjectConfig,
    /// `project_config` merged into `settings`; what checks actually use.
    pub options: Arc<Settings>,
    /// Bumped on every replacement, so a document's diagnostics cache
    /// can tell a check that ran under old options apart from the
    /// current ones.
    pub options_version: u64,
    /// Whether `settings` is the client's answer (or the client has none
    /// to give) rather than the defaults installed at startup. Checking
    /// waits for this so a document isn't checked with the wrong
    /// language or rules first.
    pub settings_ready: bool,
}

impl RuntimeConfig {
    pub fn new(settings: Settings, project_config: ProjectConfig, settings_ready: bool) -> Self {
        let options = Arc::new(project_config.merged_options(&settings));
        Self {
            settings,
            project_config,
            options,
            options_version: 0,
            settings_ready,
        }
    }

    pub fn with_new_settings(&self, settings: Settings) -> Self {
        let options = Arc::new(self.project_config.merged_options(&settings));
        Self {
            settings,
            project_config: self.project_config.clone(),
            options,
            options_version: self.options_version + 1,
            settings_ready: true,
        }
    }

    pub fn with_new_project_config(&self, project_config: ProjectConfig) -> Self {
        let options = Arc::new(project_config.merged_options(&self.settings));
        Self {
            settings: self.settings.clone(),
            project_config,
            options,
            options_version: self.options_version + 1,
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
