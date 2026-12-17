use crate::config::{LanguageToolBackend, Settings};
use crate::diagnostics::{
    CheckedBlock, RawDiagnostic, diagnostic_data_for_text, make_lsp_diagnostic_for_range,
    match_utf16_range,
};
use crate::document::{Document, PreparedCheck, PreparedCheckData};
use crate::languagetool::{
    Annotation, LanguageToolClient, LanguageToolError, LanguageToolMatch, LanguageToolResponse,
};
use crate::masking::CheckBlock;
use crate::runtime_config::RuntimeConfig;
use crate::text_index::{ByteRange, TextIndex, Utf16Range};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tower_lsp_server::Client;
use tower_lsp_server::ls_types::{
    MessageType, Range, TextDocumentContentChangeEvent, TextDocumentItem,
};

/// What [`DocumentActorHandle`] sends. The actor shuts down when this
/// channel closes, i.e. when the handle is dropped.
enum ExternalEvent {
    Changed {
        version: i32,
        changes: Vec<TextDocumentContentChangeEvent>,
    },
    Saved,
}

/// What the actor sends to itself, for debounce timers and check tasks it
/// spawns to report back on. Kept on a separate channel from
/// [`ExternalEvent`] specifically because the actor holds a sender clone
/// of this one permanently, which would otherwise keep the actor alive
/// forever once dropped by its handle.
enum InternalEvent {
    DebounceElapsed(u64),
    CheckCompleted {
        generation: u64,
        checked_blocks: Vec<CheckedBlock>,
    },
}

/// Dropping this closes the document actor.
pub struct DocumentActorHandle(mpsc::UnboundedSender<ExternalEvent>);

impl DocumentActorHandle {
    pub fn changed(&self, version: i32, changes: Vec<TextDocumentContentChangeEvent>) {
        let _ = self.0.send(ExternalEvent::Changed { version, changes });
    }

    pub fn saved(&self) {
        let _ = self.0.send(ExternalEvent::Saved);
    }
}

pub fn spawn(
    client: Client,
    config: watch::Receiver<Arc<RuntimeConfig>>,
    language_tool: Arc<LanguageToolClient>,
    text_document: &TextDocumentItem,
) -> DocumentActorHandle {
    let (external_tx, external_rx) = mpsc::unbounded_channel();
    let (internal_tx, internal_rx) = mpsc::unbounded_channel();
    let actor = DocumentActor {
        document: Document::from_text_document(text_document),
        client,
        config,
        language_tool,
        internal: internal_tx,
        generation: 0,
        awaiting_settings: None,
    };
    tokio::spawn(run(actor, external_rx, internal_rx));
    DocumentActorHandle(external_tx)
}

struct DocumentActor {
    document: Document,
    client: Client,
    config: watch::Receiver<Arc<RuntimeConfig>>,
    language_tool: Arc<LanguageToolClient>,
    internal: mpsc::UnboundedSender<InternalEvent>,
    generation: u64,
    /// `Some` while the client's settings haven't been resolved yet; no
    /// check is sent until then, so the document isn't checked with the
    /// wrong language or rules first.
    awaiting_settings: Option<DeferredTriggers>,
}

/// What would have started a check while the settings were still
/// unresolved. Whether each one actually checks depends on the settings,
/// so that is decided once they arrive.
#[derive(Default)]
struct DeferredTriggers {
    open: bool,
    save: bool,
    change: bool,
}

impl DeferredTriggers {
    fn any_enabled(&self, settings: &Settings) -> bool {
        (self.open && settings.check_on_open)
            || (self.save && settings.check_on_save)
            || (self.change && settings.check_while_typing)
    }
}

async fn run(
    mut actor: DocumentActor,
    mut external: mpsc::UnboundedReceiver<ExternalEvent>,
    mut internal: mpsc::UnboundedReceiver<InternalEvent>,
) {
    let uri = actor.document.uri().clone();
    log::info!("Opened document {}", uri.as_str());

    // `borrow_and_update` also marks the current config as seen, so
    // `changed()` below only fires for updates that happen after this.
    let (settings_ready, check_on_open) = {
        let config = actor.config.borrow_and_update();
        (
            config.settings_ready,
            config.effective_settings.check_on_open,
        )
    };
    if !settings_ready {
        actor.awaiting_settings = Some(DeferredTriggers {
            open: true,
            ..DeferredTriggers::default()
        });
    } else if check_on_open {
        actor.start_check().await;
    }

    loop {
        tokio::select! {
            event = external.recv() => match event {
                Some(event) => actor.handle_external(event).await,
                None => break,
            },
            Some(event) = internal.recv() => actor.handle_internal(event).await,
            Ok(()) = actor.config.changed() => actor.config_changed().await,
        }
    }

    log::info!("Closed document {}", uri.as_str());
    actor
        .client
        .publish_diagnostics(uri, Vec::new(), None)
        .await;
}

impl DocumentActor {
    async fn config_changed(&mut self) {
        let (settings_ready, settings) = {
            let config = self.config.borrow_and_update();
            (
                config.settings_ready,
                Arc::clone(&config.effective_settings),
            )
        };
        if !settings_ready {
            return;
        }
        if let Some(deferred) = self.awaiting_settings.take()
            && !deferred.any_enabled(&settings)
        {
            return;
        }
        self.start_check().await;
    }

    async fn handle_external(&mut self, event: ExternalEvent) {
        match event {
            ExternalEvent::Changed { version, changes } => self.apply_changes(version, changes),
            ExternalEvent::Saved => {
                if let Some(deferred) = &mut self.awaiting_settings {
                    deferred.save = true;
                } else if self.config.borrow().effective_settings.check_on_save {
                    self.start_check().await;
                }
            }
        }
    }

    async fn handle_internal(&mut self, event: InternalEvent) {
        match event {
            InternalEvent::DebounceElapsed(generation) if generation == self.generation => {
                self.start_check().await;
            }
            InternalEvent::DebounceElapsed(_) => {}
            InternalEvent::CheckCompleted {
                generation,
                checked_blocks,
            } if generation == self.generation => self.publish(checked_blocks).await,
            InternalEvent::CheckCompleted { .. } => {}
        }
    }

    fn apply_changes(&mut self, version: i32, changes: Vec<TextDocumentContentChangeEvent>) {
        if self.document.version() >= version {
            log::warn!(
                "Ignoring stale document change for {} version={version}",
                self.document.uri().as_str()
            );
            return;
        }
        for change in changes {
            match change.range {
                Some(range) => self
                    .document
                    .incremental_update(version, range, &change.text),
                None => self.document.full_update(version, change.text),
            }
        }
        if let Some(deferred) = &mut self.awaiting_settings {
            deferred.change = true;
        } else if self.config.borrow().effective_settings.check_while_typing {
            self.schedule_debounced_check();
        }
    }

    fn schedule_debounced_check(&mut self) {
        self.generation += 1;
        let generation = self.generation;
        let debounce = self.config.borrow().effective_settings.debounce_ms;
        let internal = self.internal.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(debounce)).await;
            let _ = internal.send(InternalEvent::DebounceElapsed(generation));
        });
    }

    async fn start_check(&mut self) {
        self.generation += 1;
        let generation = self.generation;
        let config = Arc::clone(&self.config.borrow());
        match self.document.prepare_check(config.settings_version) {
            PreparedCheck::Check(data) => {
                let client = self.client.clone();
                let language_tool = Arc::clone(&self.language_tool);
                let internal = self.internal.clone();
                tokio::spawn(async move {
                    let checked_blocks = run_check(data, &config, &language_tool, &client).await;
                    let _ = internal.send(InternalEvent::CheckCompleted {
                        generation,
                        checked_blocks,
                    });
                });
            }
            PreparedCheck::ReuseCached | PreparedCheck::Clear => {
                self.publish(Vec::new()).await;
            }
        }
    }

    async fn publish(&mut self, checked_blocks: Vec<CheckedBlock>) {
        let diagnostics = self.document.complete_check(checked_blocks);
        let uri = self.document.uri().clone();
        let version = self.document.version();
        log::debug!(
            "Publishing {} diagnostic(s) for {} version={version}",
            diagnostics.len(),
            uri.as_str()
        );
        self.client
            .publish_diagnostics(uri, diagnostics, Some(version))
            .await;
    }
}

async fn run_check(
    data: PreparedCheckData,
    config: &RuntimeConfig,
    language_tool: &Arc<LanguageToolClient>,
    client: &Client,
) -> Vec<CheckedBlock> {
    let mut checks = tokio::task::JoinSet::new();
    for block in data.blocks {
        let language_tool = Arc::clone(language_tool);
        let settings = Arc::clone(&config.effective_settings);
        checks.spawn(async move {
            let result = language_tool
                .check_annotated(&block.annotated, &settings)
                .await;
            (block, result)
        });
    }

    let mut responses = Vec::new();
    while let Some(result) = checks.join_next().await {
        match result {
            Ok((block, Ok(response))) => responses.push((block, response)),
            Ok((_, Err(err))) => log_check_error(client, language_tool.backend(), err).await,
            Err(err) => {
                let message = format!("LanguageTool check task failed: {err}");
                log::warn!("{message}");
                client.log_message(MessageType::WARNING, message).await;
            }
        }
    }

    responses.sort_by_key(|(block, _)| block.byte_range.start.0);
    completed_blocks_from_responses(
        responses,
        &data.text,
        &data.index,
        data.version,
        &config.effective_settings,
    )
}

async fn log_check_error(client: &Client, backend: &LanguageToolBackend, err: LanguageToolError) {
    let message = match &err {
        LanguageToolError::Api { .. } if matches!(backend, LanguageToolBackend::Custom { .. }) => {
            format!(
                "LanguageTool is not reachable at {}. Is the custom server running? {err}",
                backend.endpoint()
            )
        }
        _ => format!("LanguageTool check failed: {err}"),
    };
    log::warn!("{message}");
    client.log_message(MessageType::WARNING, message).await;
}

struct TextSegment<'a> {
    lt_utf16: Utf16Range,
    doc_byte: ByteRange,
    text: &'a str,
}

fn completed_blocks_from_responses(
    responses: Vec<(CheckBlock, LanguageToolResponse)>,
    text: &str,
    index: &TextIndex,
    version: i32,
    settings: &Settings,
) -> Vec<CheckedBlock> {
    responses
        .into_iter()
        .map(|(block, response)| {
            let diagnostics =
                diagnostics_for_block(&block, response.matches, text, index, version, settings);
            CheckedBlock {
                byte_range: block.byte_range,
                diagnostics,
            }
        })
        .collect()
}

fn diagnostics_for_block(
    block: &CheckBlock,
    matches: Vec<LanguageToolMatch>,
    text: &str,
    index: &TextIndex,
    version: i32,
    settings: &Settings,
) -> Vec<RawDiagnostic> {
    let segments = text_segments_for_block(block);
    matches
        .iter()
        .filter_map(|item| match_utf16_range(item).map(|range| (item, range)))
        .filter_map(|(item, lt_range)| {
            let doc_byte_range = map_lt_range_to_doc_bytes(&segments, lt_range)?;
            let matched_text = text.get(doc_byte_range.start.0..doc_byte_range.end.0)?;
            if matched_text.trim().is_empty() || settings.is_ignored_word(matched_text) {
                return None;
            }

            let utf16_start = index.utf16_offset_for_byte(doc_byte_range.start);
            let utf16_end = index.utf16_offset_for_byte(doc_byte_range.end);
            let range = Range {
                start: index.position(utf16_start),
                end: index.position(utf16_end),
            };
            let data = diagnostic_data_for_text(matched_text.to_string(), item, settings, version);
            Some(RawDiagnostic {
                doc_byte_range,
                diagnostic: make_lsp_diagnostic_for_range(range, item, settings),
                data,
            })
        })
        .collect()
}

fn text_segments_for_block(block: &CheckBlock) -> Vec<TextSegment<'_>> {
    let mut segments = Vec::new();
    let mut lt_utf16_cursor = 0usize;
    let mut doc_byte_cursor = block.byte_range.start.0;

    for annotation in &block.annotated.annotation {
        let content = annotation_content(annotation);
        let utf16_len = content.chars().map(char::len_utf16).sum::<usize>();
        let byte_len = content.len();
        if let Annotation::Text { text } = annotation {
            segments.push(TextSegment {
                lt_utf16: Utf16Range::new(lt_utf16_cursor, lt_utf16_cursor + utf16_len),
                doc_byte: ByteRange::new(doc_byte_cursor, doc_byte_cursor + byte_len),
                text,
            });
        }
        lt_utf16_cursor += utf16_len;
        doc_byte_cursor += byte_len;
    }

    segments
}

fn annotation_content(annotation: &Annotation) -> &str {
    match annotation {
        Annotation::Text { text } => text,
        Annotation::Markup { markup, .. } => markup,
    }
}

fn map_lt_range_to_doc_bytes(
    segments: &[TextSegment<'_>],
    lt_range: Utf16Range,
) -> Option<ByteRange> {
    let segment = segments.iter().find(|segment| {
        segment.lt_utf16.start <= lt_range.start && lt_range.end <= segment.lt_utf16.end
    });
    let segment = segment?;
    let relative_start = lt_range.start.0 - segment.lt_utf16.start.0;
    let relative_end = lt_range.end.0 - segment.lt_utf16.start.0;
    let byte_start =
        segment.doc_byte.start.0 + byte_offset_for_utf16_in_text(segment.text, relative_start)?;
    let byte_end =
        segment.doc_byte.start.0 + byte_offset_for_utf16_in_text(segment.text, relative_end)?;
    Some(ByteRange::new(byte_start, byte_end))
}

fn byte_offset_for_utf16_in_text(text: &str, target: usize) -> Option<usize> {
    let mut utf16 = 0usize;
    for (byte, ch) in text.char_indices() {
        if utf16 == target {
            return Some(byte);
        }
        utf16 += ch.len_utf16();
        if utf16 == target {
            return Some(byte + ch.len_utf8());
        }
        if utf16 > target {
            return None;
        }
    }
    (utf16 == target).then_some(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languagetool::{LanguageToolCategory, LanguageToolReplacement, LanguageToolRule};
    use tower_lsp_server::ls_types::{Position, Uri};

    struct TestRequest {
        block: CheckBlock,
        text: Arc<String>,
        index: Arc<TextIndex>,
    }

    fn prepare_test_request(mut document: Document) -> TestRequest {
        let PreparedCheck::Check(prepared) = document.prepare_check(0) else {
            panic!("document should be checkable");
        };
        let block = prepared
            .blocks
            .into_iter()
            .next()
            .expect("document should have a check block");
        TestRequest {
            block,
            text: prepared.text,
            index: prepared.index,
        }
    }

    #[test]
    fn deferred_triggers_are_judged_by_the_real_settings() {
        let all_off = Settings {
            check_on_open: false,
            check_on_save: false,
            check_while_typing: false,
            ..Settings::default()
        };
        let trigger = |open, save, change| DeferredTriggers { open, save, change };

        assert!(!trigger(false, false, false).any_enabled(&Settings::default()));
        assert!(trigger(true, false, false).any_enabled(&Settings::default()));
        assert!(trigger(false, true, false).any_enabled(&Settings::default()));
        assert!(trigger(false, false, true).any_enabled(&Settings::default()));

        assert!(!trigger(true, true, true).any_enabled(&all_off));
        let save_only = Settings {
            check_on_save: true,
            ..all_off
        };
        assert!(trigger(false, true, false).any_enabled(&save_only));
        assert!(!trigger(true, false, true).any_enabled(&save_only));
    }

    #[test]
    fn builds_diagnostics_for_document() {
        let document = Document::new(
            "file:///tmp/test.txt".parse::<Uri>().unwrap(),
            1,
            Some("plaintext".to_string()),
            "This are a tset.".to_string(),
        );
        let settings = Settings::default();
        let request = prepare_test_request(document);
        let item = LanguageToolMatch {
            message: "Possible spelling mistake found.".to_string(),
            short_message: None,
            offset: 11,
            length: 4,
            replacements: vec![LanguageToolReplacement {
                value: Some("test".to_string()),
            }],
            context: Box::default(),
            sentence: String::new(),
            rule: Some(Box::new(LanguageToolRule {
                id: "MORFOLOGIK_RULE_EN_US".to_string(),
                sub_id: None,
                description: String::new(),
                urls: None,
                issue_type: Some("misspelling".to_string()),
                category: Box::new(LanguageToolCategory {
                    id: Some("TYPOS".to_string()),
                    name: None,
                }),
            })),
        };

        let diagnostics = diagnostics_for_block(
            &request.block,
            vec![item],
            &request.text,
            &request.index,
            1,
            &settings,
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].diagnostic.range.start, Position::new(0, 11));
        assert_eq!(diagnostics[0].diagnostic.range.end, Position::new(0, 15));
    }

    #[test]
    fn diagnostics_use_original_document_offsets() {
        let document = Document::new(
            "file:///tmp/test.rs".parse::<Uri>().unwrap(),
            1,
            Some("rust".to_string()),
            "let value = 1; // This are a comment.".to_string(),
        );
        let settings = Settings::default();
        let request = prepare_test_request(document);
        let item = LanguageToolMatch {
            message: "The singular demonstrative pronoun does not agree.".to_string(),
            short_message: None,
            offset: 3,
            length: 4,
            replacements: Vec::new(),
            context: Box::default(),
            sentence: String::new(),
            rule: Some(Box::new(LanguageToolRule {
                id: "THIS_NNS".to_string(),
                sub_id: None,
                description: String::new(),
                urls: None,
                issue_type: None,
                category: Box::new(LanguageToolCategory::new()),
            })),
        };

        let diagnostics = diagnostics_for_block(
            &request.block,
            vec![item],
            &request.text,
            &request.index,
            1,
            &settings,
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].diagnostic.range.start, Position::new(0, 18));
        assert_eq!(diagnostics[0].diagnostic.range.end, Position::new(0, 22));
    }

    #[test]
    fn diagnostics_drop_matches_in_markup_regions() {
        let document = Document::new(
            "file:///tmp/test.rs".parse::<Uri>().unwrap(),
            1,
            Some("rust".to_string()),
            "let typoo = 1; // This are a comment.".to_string(),
        );
        let settings = Settings::default();
        let request = prepare_test_request(document);
        let item = LanguageToolMatch {
            message: "Possible spelling mistake found.".to_string(),
            short_message: None,
            offset: 0,
            length: 2,
            replacements: Vec::new(),
            context: Box::default(),
            sentence: String::new(),
            rule: Some(Box::new(LanguageToolRule {
                id: "MORFOLOGIK_RULE_EN_US".to_string(),
                sub_id: None,
                description: String::new(),
                urls: None,
                issue_type: Some("misspelling".to_string()),
                category: Box::new(LanguageToolCategory {
                    id: Some("TYPOS".to_string()),
                    name: None,
                }),
            })),
        };

        let diagnostics = diagnostics_for_block(
            &request.block,
            vec![item],
            &request.text,
            &request.index,
            1,
            &settings,
        );
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn diagnostics_use_languagetool_utf16_offsets() {
        let document = Document::new(
            "file:///tmp/test.txt".parse::<Uri>().unwrap(),
            1,
            Some("plaintext".to_string()),
            "😀 This are a tset.".to_string(),
        );
        let settings = Settings::default();
        let request = prepare_test_request(document);
        let item = LanguageToolMatch {
            message: "The verb 'are' is plural.".to_string(),
            short_message: None,
            offset: 3,
            length: 8,
            replacements: Vec::new(),
            context: Box::default(),
            sentence: String::new(),
            rule: Some(Box::new(LanguageToolRule {
                id: "PLURAL_VERB_AFTER_THIS".to_string(),
                sub_id: None,
                description: String::new(),
                urls: None,
                issue_type: Some("grammar".to_string()),
                category: Box::new(LanguageToolCategory {
                    id: Some("GRAMMAR".to_string()),
                    name: None,
                }),
            })),
        };

        let diagnostics = diagnostics_for_block(
            &request.block,
            vec![item],
            &request.text,
            &request.index,
            1,
            &settings,
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].diagnostic.range.start, Position::new(0, 3));
        assert_eq!(diagnostics[0].diagnostic.range.end, Position::new(0, 11));

        assert_eq!(diagnostics[0].data.matched_text, "This are");
    }
}
