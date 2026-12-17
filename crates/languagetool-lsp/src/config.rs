use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tower_lsp_server::ls_types::DiagnosticSeverity;

pub const CONFIG_DIR: &str = ".zed";
pub const CONFIG_FILE: &str = "languagetool.json";

fn default_project_config_path() -> String {
    format!("{CONFIG_DIR}/{CONFIG_FILE}")
}

fn default_custom_url() -> String {
    "http://localhost:8081".to_string()
}

fn default_cloud_url() -> String {
    "https://api.languagetool.org".to_string()
}

fn default_custom_timeout_ms() -> u64 {
    10_000
}

fn default_cloud_timeout_ms() -> u64 {
    20_000
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum LanguageToolBackend {
    Custom {
        #[serde(default = "default_custom_url")]
        url: String,
        #[serde(default = "default_custom_timeout_ms")]
        timeout_ms: u64,
    },
    Cloud {
        #[serde(default)]
        username: Option<String>,
        #[serde(default)]
        api_key: Option<String>,
        #[serde(default = "default_cloud_timeout_ms")]
        timeout_ms: u64,
    },
}

impl Default for LanguageToolBackend {
    fn default() -> Self {
        LanguageToolBackend::Custom {
            url: default_custom_url(),
            timeout_ms: default_custom_timeout_ms(),
        }
    }
}

impl LanguageToolBackend {
    pub fn base_url(&self) -> String {
        match self {
            LanguageToolBackend::Custom { url, .. } => url.trim().trim_end_matches('/').to_string(),
            LanguageToolBackend::Cloud { .. } => default_cloud_url(),
        }
    }

    pub fn api_base_url(&self) -> String {
        format!("{}/v2", self.base_url())
    }

    pub fn endpoint(&self) -> String {
        format!("{}/check", self.api_base_url())
    }

    pub fn timeout(&self) -> Duration {
        let timeout_ms = match self {
            LanguageToolBackend::Custom { timeout_ms, .. } => *timeout_ms,
            LanguageToolBackend::Cloud { timeout_ms, .. } => *timeout_ms,
        };
        Duration::from_millis(timeout_ms)
    }

    /// Returns `(username, api_key)` for the `Cloud` backend, but only when
    /// both are configured and non-empty. LanguageTool's cloud API needs
    /// them as a pair, so sending just one is useless; `Custom` never has
    /// credentials at all.
    pub fn credentials(&self) -> (Option<&str>, Option<&str>) {
        let LanguageToolBackend::Cloud {
            username, api_key, ..
        } = self
        else {
            return (None, None);
        };

        match (username.as_deref(), api_key.as_deref()) {
            (Some(username), Some(api_key))
                if !username.trim().is_empty() && !api_key.trim().is_empty() =>
            {
                (Some(username), Some(api_key))
            }
            _ => (None, None),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DiagnosticSeverityConfig {
    Error,
    Warning,
    Information,
    #[default]
    Hint,
}

impl DiagnosticSeverityConfig {
    pub fn as_lsp(self) -> DiagnosticSeverity {
        match self {
            DiagnosticSeverityConfig::Error => DiagnosticSeverity::ERROR,
            DiagnosticSeverityConfig::Warning => DiagnosticSeverity::WARNING,
            DiagnosticSeverityConfig::Information => DiagnosticSeverity::INFORMATION,
            DiagnosticSeverityConfig::Hint => DiagnosticSeverity::HINT,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CheckingLevel {
    Default,
    Picky,
}

impl CheckingLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckingLevel::Default => "default",
            CheckingLevel::Picky => "picky",
        }
    }
}

/// Read once from `initializationOptions` and fixed for the lifetime of the
/// server; everything that can change at runtime lives in [`Settings`].
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct InitializationOptions {
    pub backend: LanguageToolBackend,
    pub project_config_path: String,
}

impl Default for InitializationOptions {
    fn default() -> Self {
        Self {
            backend: LanguageToolBackend::default(),
            project_config_path: default_project_config_path(),
        }
    }
}

impl InitializationOptions {
    pub fn from_value(value: Option<Value>) -> Self {
        match value {
            Some(value) => serde_json::from_value(value).unwrap_or_else(|err| {
                log::error!("Failed to parse initialization options, using defaults: {err}");
                Self::default()
            }),
            None => Self::default(),
        }
    }

    /// Resolves the configured `projectConfigPath` against the workspace
    /// root. `root` is `None` when the client opened a single file with no
    /// folder (legal per the LSP spec). A configured absolute path still
    /// resolves in that case; a relative one can't be anchored anywhere, so
    /// this returns `None`.
    pub fn resolved_project_config_path(&self, root: Option<&Path>) -> Option<PathBuf> {
        let path = PathBuf::from(self.project_config_path.trim());
        if path.is_absolute() {
            Some(path)
        } else {
            root.map(|root| root.join(path))
        }
    }

    pub fn project_config_display_path(&self) -> String {
        self.project_config_path.trim().to_string()
    }
}

/// Pulled from the client's `languagetool` configuration section; each pull
/// replaces the previous settings wholesale.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct Settings {
    pub language: String,
    pub mother_tongue: Option<String>,
    pub preferred_variants: Vec<String>,
    pub disabled_rules: Vec<String>,
    pub disabled_categories: Vec<String>,
    pub enabled_rules: Vec<String>,
    pub enabled_categories: Vec<String>,
    pub level: Option<CheckingLevel>,
    pub check_on_open: bool,
    pub check_on_save: bool,
    pub check_while_typing: bool,
    pub debounce_ms: u64,
    pub default_diagnostic_severity: DiagnosticSeverityConfig,
    pub diagnostic_severity_overrides: HashMap<String, DiagnosticSeverityConfig>,
    pub max_replacements: usize,
    pub ignored_words: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: "en-US".to_string(),
            mother_tongue: None,
            preferred_variants: Vec::new(),
            disabled_rules: Vec::new(),
            disabled_categories: Vec::new(),
            enabled_rules: Vec::new(),
            enabled_categories: Vec::new(),
            level: None,
            check_on_open: true,
            check_on_save: true,
            check_while_typing: true,
            debounce_ms: 750,
            default_diagnostic_severity: DiagnosticSeverityConfig::Hint,
            diagnostic_severity_overrides: HashMap::new(),
            max_replacements: 8,
            ignored_words: Vec::new(),
        }
    }
}

impl Settings {
    pub fn is_ignored_word(&self, word: &str) -> bool {
        let word_lower = word.to_lowercase();
        self.ignored_words.contains(&word_lower)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProjectConfig {
    #[serde(default)]
    pub ignored_words: Vec<String>,
    #[serde(default)]
    pub disabled_rules: Vec<String>,
    #[serde(default)]
    pub disabled_categories: Vec<String>,
}

impl ProjectConfig {
    pub async fn load(path: &Path) -> Self {
        let text = match tokio::fs::read_to_string(&path).await {
            Ok(text) => text,
            Err(err) => {
                log::debug!("Failed to read {}: {err}", path.display());
                return Self::default();
            }
        };

        serde_json::from_str(&text).unwrap_or_else(|err| {
            log::warn!("Failed to parse {}: {err}", path.display());
            Self::default()
        })
    }

    pub async fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let text = self.to_json_string();
        tokio::fs::write(path, text).await
    }

    pub fn to_json_string(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).expect("project config should serialize");
        text.push('\n');
        text
    }

    pub fn merged_options(&self, base: &Settings) -> Settings {
        let mut options = base.clone();
        options.ignored_words = merge_words(&self.ignored_words, &base.ignored_words);
        options.disabled_rules = merge_list(&self.disabled_rules, &base.disabled_rules);
        options.disabled_categories =
            merge_list(&self.disabled_categories, &base.disabled_categories);
        options
    }

    pub fn add_ignored_word(&mut self, word: &str) -> bool {
        let word = word.trim().to_lowercase();
        if word.is_empty() {
            return false;
        }
        push_unique_sorted(&mut self.ignored_words, word)
    }

    pub fn add_disabled_rule(&mut self, rule_id: &str) -> bool {
        let rule_id = rule_id.trim().to_uppercase();
        if rule_id.is_empty() {
            return false;
        }
        push_unique_sorted(&mut self.disabled_rules, rule_id)
    }

    pub fn add_disabled_category(&mut self, category_id: &str) -> bool {
        let category_id = category_id.trim().to_uppercase();
        if category_id.is_empty() {
            return false;
        }
        push_unique_sorted(&mut self.disabled_categories, category_id)
    }
}

fn merge_words(project: &[String], settings: &[String]) -> Vec<String> {
    project
        .iter()
        .chain(settings.iter())
        .map(|word| word.trim().to_lowercase())
        .filter(|word| !word.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn merge_list(project: &[String], settings: &[String]) -> Vec<String> {
    project
        .iter()
        .map(String::as_str)
        .chain(settings.iter().map(String::as_str))
        .map(|value| value.trim().to_uppercase())
        .filter(|value| !value.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn push_unique_sorted(values: &mut Vec<String>, value: String) -> bool {
    if values.iter().any(|existing| existing == &value) {
        return false;
    }
    values.push(value);
    values.sort();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_api_urls_from_backend_base_url() {
        let backend = LanguageToolBackend::default();
        assert_eq!(backend.base_url(), "http://localhost:8081");
        assert_eq!(backend.api_base_url(), "http://localhost:8081/v2");
        assert_eq!(backend.endpoint(), "http://localhost:8081/v2/check");

        let backend = LanguageToolBackend::Cloud {
            username: None,
            api_key: None,
            timeout_ms: default_cloud_timeout_ms(),
        };
        assert_eq!(backend.base_url(), "https://api.languagetool.org");
        assert_eq!(backend.api_base_url(), "https://api.languagetool.org/v2");
        assert_eq!(backend.endpoint(), "https://api.languagetool.org/v2/check");
    }

    #[test]
    fn backend_timeouts_default_per_variant_and_are_configurable() {
        let options = InitializationOptions::default();
        assert_eq!(options.backend.timeout(), Duration::from_millis(10_000));

        let options = InitializationOptions {
            backend: LanguageToolBackend::Cloud {
                username: None,
                api_key: None,
                timeout_ms: default_cloud_timeout_ms(),
            },
            ..InitializationOptions::default()
        };
        assert_eq!(options.backend.timeout(), Duration::from_millis(20_000));

        let options = InitializationOptions::from_value(Some(serde_json::json!({
            "backend": { "type": "custom", "timeoutMs": 5_000 }
        })));
        assert_eq!(options.backend.timeout(), Duration::from_millis(5_000));
    }

    #[test]
    fn cloud_backend_only_returns_credentials_when_both_are_set() {
        let custom = LanguageToolBackend::Custom {
            url: default_custom_url(),
            timeout_ms: default_custom_timeout_ms(),
        };
        assert_eq!(custom.credentials(), (None, None));

        let cloud_without_credentials = LanguageToolBackend::Cloud {
            username: Some("user".to_string()),
            api_key: None,
            timeout_ms: default_cloud_timeout_ms(),
        };
        assert_eq!(cloud_without_credentials.credentials(), (None, None));

        let cloud_with_credentials = LanguageToolBackend::Cloud {
            username: Some("user".to_string()),
            api_key: Some("key".to_string()),
            timeout_ms: default_cloud_timeout_ms(),
        };
        assert_eq!(
            cloud_with_credentials.credentials(),
            (Some("user"), Some("key"))
        );
    }

    #[test]
    fn parses_camel_case_initialization_options() {
        let options = InitializationOptions::from_value(Some(serde_json::json!({
            "backend": { "type": "cloud", "username": "user", "apiKey": "key" },
            "projectConfigPath": ".config/languagetool/project.json"
        })));
        assert_eq!(
            options.backend,
            LanguageToolBackend::Cloud {
                username: Some("user".to_string()),
                api_key: Some("key".to_string()),
                timeout_ms: default_cloud_timeout_ms(),
            }
        );
        assert_eq!(options.backend.base_url(), default_cloud_url());
        assert_eq!(
            options.project_config_path,
            ".config/languagetool/project.json"
        );
    }

    #[test]
    fn initialization_options_ignore_settings_keys() {
        let options = InitializationOptions::from_value(Some(serde_json::json!({
            "backend": { "type": "custom", "url": "https://lt.example.test" },
            "language": "de-DE",
            "checkOnSave": false
        })));
        assert_eq!(options.backend.base_url(), "https://lt.example.test");
        assert_eq!(options.project_config_path, ".zed/languagetool.json");
    }

    #[test]
    fn invalid_initialization_options_fall_back_to_defaults() {
        let options = InitializationOptions::from_value(Some(serde_json::json!({
            "backend": "not a backend"
        })));
        assert_eq!(options.backend, LanguageToolBackend::default());
        assert_eq!(options.project_config_path, ".zed/languagetool.json");
    }

    #[test]
    fn initialization_options_replace_backend_without_leftovers() {
        let first = InitializationOptions::from_value(Some(serde_json::json!({
            "backend": {
                "type": "custom",
                "url": "https://old.example.test",
                "timeoutMs": 5_000
            }
        })));
        assert_eq!(first.backend.base_url(), "https://old.example.test");

        let second = InitializationOptions::from_value(Some(serde_json::json!({
            "backend": { "type": "cloud" }
        })));
        assert_eq!(
            second.backend,
            LanguageToolBackend::Cloud {
                username: None,
                api_key: None,
                timeout_ms: default_cloud_timeout_ms(),
            },
            "switching backends without a `timeoutMs` should use `Cloud`'s \
             own default, not `Custom`'s leftover value"
        );
    }

    #[test]
    fn parses_camel_case_settings() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "enabledRules": ["WHITESPACE_RULE"],
            "enabledCategories": ["TYPOGRAPHY"],
            "preferredVariants": ["en-US"],
            "level": "picky",
            "checkOnSave": false,
            "defaultDiagnosticSeverity": "warning"
        }))
        .unwrap();
        assert_eq!(settings.enabled_rules, vec!["WHITESPACE_RULE"]);
        assert_eq!(settings.enabled_categories, vec!["TYPOGRAPHY"]);
        assert_eq!(settings.preferred_variants, vec!["en-US"]);
        assert_eq!(settings.level, Some(CheckingLevel::Picky));
        assert!(!settings.check_on_save);
        assert_eq!(
            settings.default_diagnostic_severity,
            DiagnosticSeverityConfig::Warning
        );
    }

    #[test]
    fn settings_ignore_initialization_option_keys() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "backend": { "type": "cloud" },
            "projectConfigPath": ".idea/languagetool.json",
            "language": "de-DE"
        }))
        .unwrap();
        assert_eq!(
            settings,
            Settings {
                language: "de-DE".to_string(),
                ..Settings::default()
            }
        );
    }

    #[test]
    fn parses_diagnostic_severity_overrides() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "diagnosticSeverityOverrides": {
                "MORFOLOGIK_RULE": "warning"
            }
        }))
        .unwrap();
        assert_eq!(
            settings.diagnostic_severity_overrides,
            HashMap::from([(
                "MORFOLOGIK_RULE".to_string(),
                DiagnosticSeverityConfig::Warning
            )])
        );
    }

    #[test]
    fn settings_dropped_keys_revert_to_default() {
        // Pulled settings are a full replacement, not merged with whatever
        // was active before: a key the user removes from their config
        // reverts to the server default instead of lingering.
        let first: Settings = serde_json::from_value(serde_json::json!({
            "language": "de-DE",
            "debounceMs": 100,
            "checkOnSave": false
        }))
        .unwrap();
        assert_eq!(first.language, "de-DE");
        assert_eq!(first.debounce_ms, 100);
        assert!(!first.check_on_save);

        let second: Settings = serde_json::from_value(serde_json::json!({
            "debounceMs": 200
        }))
        .unwrap();
        assert_eq!(second.debounce_ms, 200);
        assert_eq!(
            second.language,
            Settings::default().language,
            "a dropped setting should revert to the default, not `first`'s value"
        );
        assert!(second.check_on_save);
    }

    #[test]
    fn resolves_project_config_paths() {
        let root = Path::new("/tmp/workspace");
        let options = InitializationOptions::default();
        assert_eq!(
            options.resolved_project_config_path(Some(root)),
            Some(PathBuf::from("/tmp/workspace/.zed/languagetool.json"))
        );
        assert_eq!(
            options.project_config_display_path(),
            ".zed/languagetool.json"
        );

        let options = InitializationOptions {
            project_config_path: ".idea/languagetool.json".to_string(),
            ..Default::default()
        };
        assert_eq!(
            options.resolved_project_config_path(Some(root)),
            Some(PathBuf::from("/tmp/workspace/.idea/languagetool.json"))
        );

        let options = InitializationOptions {
            project_config_path: "/tmp/languagetool.json".to_string(),
            ..Default::default()
        };
        assert_eq!(
            options.resolved_project_config_path(Some(root)),
            Some(PathBuf::from("/tmp/languagetool.json"))
        );
    }

    #[test]
    fn resolved_project_config_path_without_root_requires_an_absolute_path() {
        let options = InitializationOptions {
            project_config_path: ".zed/languagetool.json".to_string(),
            ..Default::default()
        };
        assert_eq!(options.resolved_project_config_path(None), None);

        let options = InitializationOptions {
            project_config_path: "/tmp/languagetool.json".to_string(),
            ..Default::default()
        };
        assert_eq!(
            options.resolved_project_config_path(None),
            Some(PathBuf::from("/tmp/languagetool.json"))
        );
    }

    #[test]
    fn project_config_merges_with_settings() {
        let project = ProjectConfig {
            ignored_words: vec!["Zed".to_string()],
            disabled_rules: vec!["foo_rule".to_string()],
            disabled_categories: vec!["style".to_string()],
        };
        let base = Settings {
            ignored_words: vec!["LanguageTool".to_string()],
            disabled_rules: vec!["bar_rule".to_string()],
            disabled_categories: vec!["grammar".to_string()],
            ..Default::default()
        };

        let options = project.merged_options(&base);
        assert_eq!(options.ignored_words, vec!["languagetool", "zed"]);
        assert_eq!(options.disabled_rules, vec!["BAR_RULE", "FOO_RULE"]);
        assert_eq!(options.disabled_categories, vec!["GRAMMAR", "STYLE"]);
    }

    #[test]
    fn add_config_values_are_unique_and_normalized() {
        let mut project = ProjectConfig::default();
        assert!(project.add_ignored_word(" Zed "));
        assert!(!project.add_ignored_word("zed"));
        assert!(project.add_disabled_rule(" foo_rule "));
        assert!(project.add_disabled_category(" grammar "));
        assert_eq!(project.ignored_words, vec!["zed"]);
        assert_eq!(project.disabled_rules, vec!["FOO_RULE"]);
        assert_eq!(project.disabled_categories, vec!["GRAMMAR"]);
    }

    #[test]
    fn serializes_flat_project_config() {
        let mut project = ProjectConfig::default();
        project.add_ignored_word("zed");
        project.add_disabled_rule("whitespace_rule");
        project.add_disabled_category("typography");

        let text = project.to_json_string();
        assert!(text.contains("\"ignored_words\""));
        assert!(text.contains("\"disabled_rules\""));
        assert!(text.contains("\"disabled_categories\""));
        assert!(!text.contains("\"languagetool\""));
    }
}
