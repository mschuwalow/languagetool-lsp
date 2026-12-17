use crate::config::{InitializationOptions, ProjectConfig, Settings};
use crate::project_config_watcher::{self, ProjectConfigChanged};
use crate::runtime_config::RuntimeConfig;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, watch};

type ProjectConfigUpdate = Box<dyn FnOnce(&mut ProjectConfig) -> bool + Send>;

enum ConfigEvent {
    ApplySettings(Box<Settings>),
    MarkSettingsReady,
    UpdateProjectConfig(ProjectConfigUpdate, oneshot::Sender<Result<(), String>>),
}

#[derive(Clone)]
pub struct ConfigActorHandle(mpsc::UnboundedSender<ConfigEvent>);

impl ConfigActorHandle {
    pub fn apply_settings(&self, settings: Settings) {
        let _ = self.0.send(ConfigEvent::ApplySettings(Box::new(settings)));
    }

    /// For when the client had no (valid) settings to give: keeps the
    /// current ones but lets checks start.
    pub fn mark_settings_ready(&self) {
        let _ = self.0.send(ConfigEvent::MarkSettingsReady);
    }

    pub async fn update_project_config(
        &self,
        update: impl FnOnce(&mut ProjectConfig) -> bool + Send + 'static,
    ) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let _ = self
            .0
            .send(ConfigEvent::UpdateProjectConfig(Box::new(update), reply_tx));
        reply_rx
            .await
            .unwrap_or_else(|_| Err("the config actor is gone".to_string()))
    }
}

pub async fn spawn(
    root: Option<PathBuf>,
    init_options: &InitializationOptions,
    settings_ready: bool,
) -> (ConfigActorHandle, watch::Receiver<Arc<RuntimeConfig>>) {
    let project_config_path = init_options.resolved_project_config_path(root.as_deref());
    let project_config = load_project_config(project_config_path.as_deref()).await;
    let runtime_config = Arc::new(RuntimeConfig::new(
        Settings::default(),
        project_config,
        settings_ready,
    ));

    let watcher_events = project_config_watcher::spawn(project_config_path.clone());

    let (config_tx, config_rx) = watch::channel(runtime_config);
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let actor = ConfigActor {
        project_config_path,
        config_tx,
    };
    tokio::spawn(run(actor, events_rx, watcher_events));

    (ConfigActorHandle(events_tx), config_rx)
}

struct ConfigActor {
    project_config_path: Option<PathBuf>,
    config_tx: watch::Sender<Arc<RuntimeConfig>>,
}

impl ConfigActor {
    fn current(&self) -> Arc<RuntimeConfig> {
        Arc::clone(&self.config_tx.borrow())
    }

    fn apply_settings(&self, settings: Settings) {
        let current = self.current();
        if current.settings == settings {
            self.mark_settings_ready();
            return;
        }
        let _ = self
            .config_tx
            .send(Arc::new(current.with_new_settings(settings)));
    }

    fn mark_settings_ready(&self) {
        let current = self.current();
        if !current.settings_ready {
            let _ = self.config_tx.send(Arc::new(current.with_settings_ready()));
        }
    }

    async fn project_config_changed(&self) {
        let current = self.current();
        let project_config = load_project_config(self.project_config_path.as_deref()).await;
        if project_config == current.project_config {
            return;
        }

        log::info!("Project config file changed on disk; reloading");
        let new_config = current.with_new_project_config(project_config);
        let _ = self.config_tx.send(Arc::new(new_config));
    }

    // Only writes to disk; the project config watcher notices the change
    // and feeds it back through `project_config_changed`, so there's one
    // single path for installing a new project config regardless of
    // whether it came from a hand edit or from here.
    async fn update_project_config(&self, update: ProjectConfigUpdate) -> Result<(), String> {
        let Some(path) = self.project_config_path.as_deref() else {
            return Err(
                "No workspace folder is open and `projectConfigPath` is not an absolute path; \
                 can't persist project config"
                    .to_string(),
            );
        };

        let mut project_config = self.current().project_config.clone();
        if !update(&mut project_config) {
            return Ok(());
        }

        project_config
            .save(path)
            .await
            .map_err(|err| format!("Failed to save project config: {err}"))?;
        log::info!(
            "Saved LanguageTool project config to {}; the project config watcher will pick up \
             the change",
            path.display()
        );
        Ok(())
    }
}

async fn run(
    actor: ConfigActor,
    mut events: mpsc::UnboundedReceiver<ConfigEvent>,
    mut watcher_events: mpsc::UnboundedReceiver<ProjectConfigChanged>,
) {
    loop {
        tokio::select! {
            event = events.recv() => {
                let Some(event) = event else { break };
                match event {
                    ConfigEvent::ApplySettings(settings) => actor.apply_settings(*settings),
                    ConfigEvent::MarkSettingsReady => actor.mark_settings_ready(),
                    ConfigEvent::UpdateProjectConfig(update, reply) => {
                        let _ = reply.send(actor.update_project_config(update).await);
                    }
                }
            }
            changed = watcher_events.recv() => {
                let Some(ProjectConfigChanged) = changed else { break };
                actor.project_config_changed().await;
            }
        }
    }
}

async fn load_project_config(path: Option<&Path>) -> ProjectConfig {
    match path {
        Some(path) => ProjectConfig::load(path).await,
        None => ProjectConfig::default(),
    }
}
