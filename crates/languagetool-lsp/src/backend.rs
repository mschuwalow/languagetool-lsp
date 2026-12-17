use crate::config::{InitializationOptions, Settings};
use crate::config_actor::{self, ConfigActorHandle};
use crate::diagnostics::{SOURCE, parse_diagnostic_data};
use crate::document_actor::{self, DocumentActorHandle};
use crate::languagetool::LanguageToolClient;
use crate::runtime_config::RuntimeConfig;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, watch};
use tower_lsp_server::Client;
use tower_lsp_server::jsonrpc::{Error as RpcError, Result as RpcResult};
use tower_lsp_server::ls_types::*;

const COMMAND_IGNORE_WORD: &str = "languagetool.ignoreWordInWorkspace";
const COMMAND_DISABLE_RULE: &str = "languagetool.disableRuleInWorkspace";
const COMMAND_DISABLE_CATEGORY: &str = "languagetool.disableCategoryInWorkspace";

const SETTINGS_SECTION: &str = "languagetool";
const CONFIGURATION_REGISTRATION_ID: &str = "languagetool-config";

/// What the client advertised in `initialize` about how it provides
/// settings.
#[derive(Debug, Clone, Copy)]
pub struct ConfigurationSupport {
    /// `workspace/configuration`: settings are pulled from the client.
    pub pull: bool,
    /// `workspace/didChangeConfiguration` can be registered for at runtime.
    pub did_change_dynamic_registration: bool,
}

pub struct LanguageServerBackend {
    client: Client,
    init_options: InitializationOptions,
    language_tool: Arc<LanguageToolClient>,
    configuration_support: ConfigurationSupport,
    client_request_timeout: Duration,
    config: watch::Receiver<Arc<RuntimeConfig>>,
    config_actor: ConfigActorHandle,
    settings_puller: SettingsPuller,
    documents: Mutex<HashMap<String, DocumentActorHandle>>,
}

impl LanguageServerBackend {
    pub async fn new(
        client: Client,
        root: Option<PathBuf>,
        init_options: InitializationOptions,
        configuration_support: ConfigurationSupport,
        client_request_timeout: Duration,
    ) -> Self {
        let (config_actor, config) =
            config_actor::spawn(root, &init_options, !configuration_support.pull).await;
        let language_tool = Arc::new(LanguageToolClient::new(&init_options.backend));
        let settings_puller = SettingsPuller {
            client: client.clone(),
            config_actor: config_actor.clone(),
            lock: Arc::new(Mutex::new(())),
            timeout: client_request_timeout,
        };
        Self {
            client,
            init_options,
            language_tool,
            configuration_support,
            client_request_timeout,
            config,
            config_actor,
            settings_puller,
            documents: Mutex::new(HashMap::new()),
        }
    }

    pub fn endpoint(&self) -> String {
        self.init_options.backend.endpoint()
    }

    pub async fn initialized(&self) {
        let endpoint = self.endpoint();
        log::info!("LanguageTool LSP ready: {endpoint}");
        self.client
            .log_message(
                MessageType::INFO,
                format!("LanguageTool LSP ready: {endpoint}"),
            )
            .await;

        // Requests to the client are awaited on their own task so this
        // handler never waits on the client's reply.
        let client = self.client.clone();
        let support = self.configuration_support;
        let timeout = self.client_request_timeout;
        let puller = self.settings_puller.clone();
        tokio::spawn(async move {
            if support.did_change_dynamic_registration {
                register_for_configuration_changes(&client, timeout).await;
            }
            if support.pull {
                puller.pull().await;
            }
        });
    }

    pub async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        if self.configuration_support.pull {
            let puller = self.settings_puller.clone();
            tokio::spawn(async move { puller.pull().await });
            return;
        }

        match params.settings.get(SETTINGS_SECTION) {
            Some(settings) if !settings.is_null() => {
                self.settings_puller.apply(settings.clone()).await;
            }
            _ => log::debug!("Ignoring configuration change without `{SETTINGS_SECTION}` settings"),
        }
    }

    pub async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri.as_str().to_string();
        let handle = document_actor::spawn(
            self.client.clone(),
            self.config.clone(),
            Arc::clone(&self.language_tool),
            &params.text_document,
        );
        if self
            .documents
            .lock()
            .await
            .insert(uri.clone(), handle)
            .is_some()
        {
            log::warn!("Document {uri} was already open; replacing with a new one");
        }
    }

    pub async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;
        let documents = self.documents.lock().await;
        let Some(handle) = documents.get(uri.as_str()) else {
            log::error!("Received change for unopened document {}", uri.as_str());
            return;
        };
        handle.changed(params.text_document.version, params.content_changes);
    }

    pub async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let uri = params.text_document.uri;
        log::info!("Saved document {}", uri.as_str());
        if let Some(handle) = self.documents.lock().await.get(uri.as_str()) {
            handle.saved();
        }
    }

    pub async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.documents
            .lock()
            .await
            .remove(params.text_document.uri.as_str());
    }

    pub async fn code_action(
        &self,
        params: CodeActionParams,
    ) -> RpcResult<Option<CodeActionResponse>> {
        let mut actions = Vec::new();
        let uri = params.text_document.uri;
        let project_config_display_path = self.init_options.project_config_display_path();

        for diagnostic in params.context.diagnostics {
            if diagnostic.source.as_deref() != Some(SOURCE) {
                continue;
            }
            let Some(data) = parse_diagnostic_data(&diagnostic) else {
                continue;
            };

            for replacement in data.replacements {
                if replacement.is_empty() {
                    continue;
                }
                actions.push(CodeActionOrCommand::CodeAction(make_replacement_action(
                    &uri,
                    &diagnostic,
                    &replacement,
                    data.document_version,
                )));
            }

            if !data.matched_text.trim().is_empty()
                && !data.matched_text.chars().any(char::is_whitespace)
            {
                actions.push(CodeActionOrCommand::Command(make_command(
                    format!(
                        "Ignore '{}' in {}",
                        data.matched_text, project_config_display_path
                    ),
                    COMMAND_IGNORE_WORD,
                    data.matched_text.clone(),
                )));
            }

            actions.push(CodeActionOrCommand::Command(make_command(
                format!(
                    "Disable rule '{}' in {}",
                    data.rule_id, project_config_display_path
                ),
                COMMAND_DISABLE_RULE,
                data.rule_id.clone(),
            )));

            if let Some(category_id) = data.category_id {
                actions.push(CodeActionOrCommand::Command(make_command(
                    format!(
                        "Disable category '{category_id}' in {}",
                        project_config_display_path
                    ),
                    COMMAND_DISABLE_CATEGORY,
                    category_id,
                )));
            }
        }

        Ok((!actions.is_empty()).then_some(actions))
    }

    pub async fn handle_execute_command(&self, params: ExecuteCommandParams) -> RpcResult<()> {
        log::info!("Executing command {}", params.command);
        let first_arg = params.arguments.first().and_then(Value::as_str);
        let result = match (params.command.as_str(), first_arg) {
            (COMMAND_IGNORE_WORD, Some(word)) => {
                let word = word.to_string();
                self.config_actor
                    .update_project_config(move |config| config.add_ignored_word(&word))
                    .await
            }
            (COMMAND_DISABLE_RULE, Some(rule_id)) => {
                let rule_id = rule_id.to_string();
                self.config_actor
                    .update_project_config(move |config| config.add_disabled_rule(&rule_id))
                    .await
            }
            (COMMAND_DISABLE_CATEGORY, Some(category_id)) => {
                let category_id = category_id.to_string();
                self.config_actor
                    .update_project_config(move |config| config.add_disabled_category(&category_id))
                    .await
            }
            _ => {
                log::warn!("Unknown or invalid command: {}", params.command);
                Ok(())
            }
        };
        result.map_err(RpcError::invalid_params)
    }
}

/// Fetches settings from the client and hands them to the config actor.
/// Pulls are serialized through `lock`, so a slow response can't be
/// applied over the result of a pull that started after it.
#[derive(Clone)]
struct SettingsPuller {
    client: Client,
    config_actor: ConfigActorHandle,
    lock: Arc<Mutex<()>>,
    timeout: Duration,
}

impl SettingsPuller {
    async fn pull(&self) {
        let _serialized = self.lock.lock().await;
        let items = vec![ConfigurationItem {
            scope_uri: None,
            section: Some(SETTINGS_SECTION.to_string()),
        }];
        match tokio::time::timeout(self.timeout, self.client.configuration(items)).await {
            Ok(Ok(values)) => match values.into_iter().next() {
                Some(settings) => self.apply(settings).await,
                None => {
                    self.keep_previous("the client returned no configuration for it".to_string())
                        .await
                }
            },
            Ok(Err(err)) => {
                self.keep_previous(format!("fetching it from the client failed: {err}"))
                    .await
            }
            Err(_) => {
                self.keep_previous(format!(
                    "the client didn't answer within {:?}",
                    self.timeout
                ))
                .await
            }
        }
    }

    /// `null` is how clients say "nothing configured", which is a full
    /// answer like any other and so resets to the defaults.
    async fn apply(&self, settings: Value) {
        if settings.is_null() {
            self.config_actor.apply_settings(Settings::default());
            return;
        }

        match serde_json::from_value::<Settings>(settings) {
            Ok(settings) => {
                log::info!("LanguageTool configuration changed; reloading settings");
                self.config_actor.apply_settings(settings);
            }
            Err(err) => {
                self.keep_previous(format!("it is invalid: {err}")).await;
            }
        }
    }

    async fn keep_previous(&self, reason: String) {
        let message =
            format!("Ignoring LanguageTool settings; keeping previous settings: {reason}");
        log::error!("{message}");
        self.client.log_message(MessageType::ERROR, message).await;
        self.config_actor.mark_settings_ready();
    }
}

async fn register_for_configuration_changes(client: &Client, timeout: Duration) {
    let registration = Registration {
        id: CONFIGURATION_REGISTRATION_ID.to_string(),
        method: "workspace/didChangeConfiguration".to_string(),
        register_options: None,
    };
    match tokio::time::timeout(timeout, client.register_capability(vec![registration])).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => log::warn!("Failed to register for configuration changes: {err}"),
        Err(_) => log::warn!(
            "The client didn't answer the registration for configuration changes within \
             {timeout:?}"
        ),
    }
}

fn make_replacement_action(
    uri: &Uri,
    diagnostic: &Diagnostic,
    replacement: &str,
    document_version: i32,
) -> CodeAction {
    let edit = TextEdit {
        range: diagnostic.range,
        new_text: replacement.to_string(),
    };

    CodeAction {
        title: format!("Replace with '{replacement}'"),
        kind: Some(CodeActionKind::QUICKFIX),
        diagnostics: Some(vec![diagnostic.clone()]),
        edit: Some(WorkspaceEdit {
            changes: None,
            document_changes: Some(DocumentChanges::Edits(vec![TextDocumentEdit {
                text_document: OptionalVersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: Some(document_version),
                },
                edits: vec![OneOf::Left(edit)],
            }])),
            change_annotations: None,
        }),
        command: None,
        is_preferred: None,
        disabled: None,
        data: None,
    }
}

fn make_command(title: String, command: &str, argument: String) -> Command {
    Command {
        title,
        command: command.to_string(),
        arguments: Some(vec![Value::String(argument)]),
    }
}
