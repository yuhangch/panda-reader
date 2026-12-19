use panda_core::{
    ArticleCursor, MarkField, PreparedArticle, ReaderSnapshot, Scope, TranslationLayout,
};
use panda_plugins::{CommunityPlugin, PluginSummary};
use panda_providers::ProviderKind;
use tokio::sync::oneshot;

pub struct ConnectOutcome {
    pub account_name: String,
}

/// Captured when a command enters the service queue so later workspace switches
/// cannot redirect its database operation.
pub struct QueuedCommand {
    pub workspace: String,
    pub command: Command,
}

impl QueuedCommand {
    pub fn capture(workspace: &str, command: Command) -> Self {
        Self {
            workspace: workspace.to_owned(),
            command,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TitleTranslationInput {
    pub id: i64,
    pub title: String,
}
#[derive(Clone, Debug, Default)]
pub struct TitleTranslationOutcome {
    pub translated: Vec<(i64, String, String, String)>,
    pub usage: Vec<panda_core::TranslationUsage>,
    pub status: Option<TitleTranslationStatus>,
}

#[derive(Clone, Debug)]
pub enum TitleTranslationStatus {
    Info(String),
    Error(String),
}

pub enum Command {
    CommunityPluginCatalog {
        reply: oneshot::Sender<Result<Vec<CommunityPlugin>, String>>,
    },
    InstallCommunityPlugin {
        id: String,
        reply: oneshot::Sender<Result<Vec<PluginSummary>, String>>,
    },
    PluginList {
        reply: oneshot::Sender<Result<Vec<PluginSummary>, String>>,
    },
    ReloadPlugins {
        reply: oneshot::Sender<Result<Vec<PluginSummary>, String>>,
    },
    SetPluginEnabled {
        id: String,
        enabled: bool,
        reply: oneshot::Sender<Result<Vec<PluginSummary>, String>>,
    },
    ImportPlugin {
        source: String,
        reply: oneshot::Sender<Result<Vec<PluginSummary>, String>>,
    },
    RemovePlugin {
        id: String,
        reply: oneshot::Sender<Result<Vec<PluginSummary>, String>>,
    },
    Snapshot {
        scope: Scope,
        search: String,
        limit: i64,
        after: Option<ArticleCursor>,
        include_feeds: bool,
        reply: oneshot::Sender<Result<ReaderSnapshot, String>>,
    },
    Article {
        id: i64,
        show_translation: bool,
        translation_layout: TranslationLayout,
        hide_images: bool,
        paragraph_indent: bool,
        reply: oneshot::Sender<Result<PreparedArticle, String>>,
    },
    SaveReadingProgress {
        id: i64,
        progress: f32,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Connect {
        kind: ProviderKind,
        endpoint: String,
        username: String,
        secret: String,
        reply: oneshot::Sender<Result<ConnectOutcome, String>>,
    },
    Disconnect {
        kind: ProviderKind,
        reply: oneshot::Sender<Result<(), String>>,
    },
    AddFeed {
        url: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    RemoveFeed {
        id: i64,
        reply: oneshot::Sender<Result<(), String>>,
    },
    UpdateFeed {
        id: i64,
        title: String,
        folder: Option<String>,
        feed_url: String,
        auto_translate_titles: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    SetFeedAutoTranslateTitles {
        id: i64,
        enabled: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    ResetTitleTranslationCutoffs {
        reply: oneshot::Sender<Result<(), String>>,
    },
    RefreshFeed {
        id: i64,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    Refresh {
        force: bool,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    Mark {
        id: i64,
        field: MarkField,
        value: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    MarkAllRead {
        scope: Scope,
        search: String,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    Extract {
        id: i64,
        /// When false, skip network fetch if `extracted_html` already exists.
        force: bool,
        extractor: panda_core::ContentExtractor,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Translate {
        id: i64,
        target_lang: String,
        content_revision: i64,
        translator_id: String,
        translation_layout: TranslationLayout,
        hide_images: bool,
        paragraph_indent: bool,
        progress: tokio::sync::mpsc::UnboundedSender<PreparedArticle>,
        reply: oneshot::Sender<Result<PreparedArticle, String>>,
    },
    TranslateTitles {
        items: Vec<TitleTranslationInput>,
        target_lang: String,
        force: bool,
        reply: oneshot::Sender<Result<TitleTranslationOutcome, String>>,
    },
    TranslationUsage {
        reply: oneshot::Sender<Result<Vec<panda_core::TranslationUsage>, String>>,
    },
    ImportOpml {
        file: std::path::PathBuf,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    ExportOpml {
        reply: oneshot::Sender<Result<String, String>>,
    },
    ImportBackupFeeds {
        feeds: Vec<panda_store::BackupFeed>,
        reply: oneshot::Sender<Result<usize, String>>,
    },
}

impl Command {
    pub fn reject(self, message: String) {
        match self {
            Self::CommunityPluginCatalog { reply } => {
                let _ = reply.send(Err(message));
            }
            Self::InstallCommunityPlugin { reply, .. }
            | Self::PluginList { reply }
            | Self::ReloadPlugins { reply }
            | Self::SetPluginEnabled { reply, .. }
            | Self::ImportPlugin { reply, .. }
            | Self::RemovePlugin { reply, .. } => {
                let _ = reply.send(Err(message));
            }
            Self::Snapshot { reply, .. } => {
                let _ = reply.send(Err(message));
            }
            Self::Article { reply, .. } | Self::Translate { reply, .. } => {
                let _ = reply.send(Err(message));
            }
            Self::SaveReadingProgress { reply, .. }
            | Self::Disconnect { reply, .. }
            | Self::AddFeed { reply, .. }
            | Self::RemoveFeed { reply, .. }
            | Self::UpdateFeed { reply, .. }
            | Self::SetFeedAutoTranslateTitles { reply, .. }
            | Self::ResetTitleTranslationCutoffs { reply }
            | Self::Mark { reply, .. }
            | Self::Extract { reply, .. } => {
                let _ = reply.send(Err(message));
            }
            Self::Connect { reply, .. } => {
                let _ = reply.send(Err(message));
            }
            Self::RefreshFeed { reply, .. }
            | Self::Refresh { reply, .. }
            | Self::MarkAllRead { reply, .. }
            | Self::ImportOpml { reply, .. } => {
                let _ = reply.send(Err(message));
            }
            Self::TranslateTitles { reply, .. } => {
                let _ = reply.send(Err(message));
            }
            Self::TranslationUsage { reply } => {
                let _ = reply.send(Err(message));
            }
            Self::ExportOpml { reply } => {
                let _ = reply.send(Err(message));
            }
            Self::ImportBackupFeeds { reply, .. } => {
                let _ = reply.send(Err(message));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_command_keeps_the_workspace_captured_at_enqueue_time() {
        let mut active_workspace = String::from("provider:miniflux");
        let (reply, _result) = oneshot::channel();
        let queued = QueuedCommand::capture(
            &active_workspace,
            Command::MarkAllRead {
                scope: Scope::All,
                search: String::new(),
                reply,
            },
        );

        active_workspace = "local".into();
        assert_eq!(active_workspace, "local");
        assert_eq!(queued.workspace, "provider:miniflux");
    }
}
