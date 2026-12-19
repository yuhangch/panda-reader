//! Worker lifecycle and background task execution.

use panda_providers::{ProviderKind, ProviderSettings, save_settings};

use super::articles::cache::RenderCache;
use super::command::QueuedCommand;
use super::database::DbWriter;
use super::diagnostics;
use super::{Command, dispatch};

use anyhow::{Context as _, bail};
use panda_plugins::{
    CommunityCatalog, CommunityPlugin, PluginRegistry, PluginSettings, PluginSummary,
};
use panda_providers::ProviderSettingsMap;
use std::{
    any::Any,
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use tokio::sync::{mpsc, oneshot};

pub(super) use super::task_coordinator::{
    background_job, job, long_job, title_job, try_background_job, try_long_job,
};

pub(super) type TranslationJobKey = (String, i64, String, i64, String, String);

const MAX_PLUGIN_DOWNLOAD_BYTES: usize = 8 * 1024 * 1024;
const COMMUNITY_PLUGIN_CATALOG_URL: &str = "https://raw.githubusercontent.com/yuhangch/panda-reader/refs/heads/main/plugins/community/index.json";
const MAX_PLUGIN_CATALOG_BYTES: usize = 2 * 1024 * 1024;
const COMMAND_QUEUE_CAPACITY: usize = 512;

#[derive(Clone)]
pub struct AppServices {
    sender: mpsc::Sender<QueuedCommand>,
    workspace: Arc<RwLock<String>>,
    detailed_sync_logging: Arc<AtomicBool>,
    article_fetch_network: Arc<RwLock<super::ArticleFetchNetwork>>,
    database_path: PathBuf,
    status: tokio::sync::watch::Receiver<ServiceStatus>,
    search_index_complete: tokio::sync::watch::Receiver<bool>,
    pub(super) article_work_cancellations: ArticleWorkCancellations,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceStatus {
    Starting,
    Ready,
    Failed(String),
}

type ArticleWorkKey = (String, i64);
type ArticleWorkCancellations =
    Arc<Mutex<HashMap<ArticleWorkKey, Vec<(u64, tokio::sync::watch::Sender<bool>)>>>>;

pub(super) fn register_article_work(
    cancellations: &ArticleWorkCancellations,
    workspace: &str,
    article_id: i64,
) -> (u64, tokio::sync::watch::Receiver<bool>) {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let (sender, receiver) = tokio::sync::watch::channel(false);
    lock_mutex(cancellations, "article task cancellation")
        .entry((workspace.to_owned(), article_id))
        .or_default()
        .push((id, sender));
    (id, receiver)
}

pub(super) fn finish_article_work(
    cancellations: &ArticleWorkCancellations,
    workspace: &str,
    article_id: i64,
    id: u64,
) {
    let mut cancellations = lock_mutex(cancellations, "article task cancellation");
    let key = (workspace.to_owned(), article_id);
    if let Some(tasks) = cancellations.get_mut(&key) {
        tasks.retain(|(task_id, _)| *task_id != id);
        if tasks.is_empty() {
            cancellations.remove(&key);
        }
    }
}

fn cancel_article_work(cancellations: &ArticleWorkCancellations, workspace: &str, article_id: i64) {
    if let Some(tasks) = lock_mutex(cancellations, "article task cancellation")
        .get(&(workspace.to_owned(), article_id))
    {
        for (_, sender) in tasks {
            sender.send_replace(true);
        }
    }
}

pub(super) async fn wait_for_article_work_cancel(mut receiver: tokio::sync::watch::Receiver<bool>) {
    if !*receiver.borrow() {
        let _ = receiver.changed().await;
    }
}

impl AppServices {
    pub fn start(
        path: PathBuf,
        provider_settings_path: PathBuf,
        translator_path: PathBuf,
        plugin_dir: PathBuf,
        active_workspace: &str,
        initial_settings: ProviderSettingsMap,
        detailed_sync_logging: bool,
        log_retention_days: u16,
        article_fetch_network: super::ArticleFetchNetwork,
    ) -> Self {
        diagnostics::set_log_retention_days(log_retention_days, &path);
        let database_path = path.clone();
        let settings = Arc::new(RwLock::new(initial_settings));
        let workspace = Arc::new(RwLock::new(active_workspace.to_owned()));
        let article_work_cancellations = Arc::new(Mutex::new(HashMap::new()));
        let worker_article_work_cancellations = article_work_cancellations.clone();
        let detailed_sync_logging = Arc::new(AtomicBool::new(detailed_sync_logging));
        let worker_detailed_sync_logging = detailed_sync_logging.clone();
        let article_fetch_network = Arc::new(RwLock::new(article_fetch_network));
        let worker_article_fetch_network = article_fetch_network.clone();
        let body_cache = Arc::new(Mutex::new(RenderCache::default()));
        let (sender, mut receiver) = mpsc::channel::<QueuedCommand>(COMMAND_QUEUE_CAPACITY);
        let (status_sender, status) = tokio::sync::watch::channel(ServiceStatus::Starting);
        let (index_complete_sender, search_index_complete) = tokio::sync::watch::channel(false);
        thread::Builder::new()
            .name("panda-reader-services".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("failed to start services runtime");
                runtime.block_on(async move {
                    let writer = match DbWriter::start(path.clone()) {
                        Ok(writer) => writer,
                        Err(error) => {
                            eprintln!("could not start Panda Reader database writer: {error:#}");
                            let message = format!("Could not start the database: {error:#}");
                            status_sender.send_replace(ServiceStatus::Failed(message.clone()));
                            while let Some(queued) = receiver.recv().await {
                                queued.command.reject(message.clone());
                            }
                            return;
                        }
                    };
                    let index_writer = writer.clone();
                    let index_thread = thread::Builder::new()
                        .name("panda-reader-search-index".into())
                        .spawn(move || {
                            // Keep startup and synchronization responsive while an older library is indexed.
                            thread::sleep(std::time::Duration::from_secs(2));
                            loop {
                                let indexed = index_writer
                                    .write_low_priority("local".into(), |store| {
                                        store.index_search_batch(50)
                                    });
                                match indexed {
                                    Ok(true) => {
                                        index_complete_sender.send_replace(true);
                                        break;
                                    }
                                    Ok(false) => {
                                        thread::sleep(std::time::Duration::from_millis(50))
                                    }
                                    Err(error) => {
                                        eprintln!(
                                            "could not build article search index: {error:#}"
                                        );
                                        break;
                                    }
                                }
                            }
                        });
                    if let Err(error) = index_thread {
                        eprintln!("could not start article search index worker: {error}");
                    }
                    let state = WorkerState {
                        path: path.clone(),
                        translator_path,
                        database: writer,
                        plugin_dir: plugin_dir.clone(),
                        plugin_registry: Arc::new(RwLock::new(Arc::new(load_plugin_registry(
                            &plugin_dir,
                        )))),
                        plugin_operations: Arc::new(Mutex::new(())),
                        provider_settings_path,
                        provider_settings: settings.clone(),
                        detailed_sync_logging: worker_detailed_sync_logging,
                        article_fetch_network: worker_article_fetch_network,
                        body_cache,
                        title_translation_attempted: Arc::new(Mutex::new(HashMap::new())),
                        provider_connection_generations: Arc::new(Mutex::new(HashMap::new())),
                        translation_jobs: Arc::new(Mutex::new(HashMap::new())),
                        latest_translation: Arc::new(Mutex::new(HashMap::new())),
                        article_work_cancellations: worker_article_work_cancellations,
                    };
                    status_sender.send_replace(ServiceStatus::Ready);
                    loop {
                        let Some(command) = receiver.recv().await else {
                            break;
                        };
                        if let Err(panic) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                dispatch::handle(command.command, command.workspace, &state)
                            }))
                        {
                            eprintln!(
                                "service command dispatcher recovered from panic: {}",
                                panic_message(&*panic)
                            );
                        }
                    }
                });
            })
            .expect("failed to start Panda Reader services thread");
        Self {
            sender,
            workspace,
            detailed_sync_logging,
            article_fetch_network,
            database_path,
            status,
            search_index_complete,
            article_work_cancellations,
        }
    }

    pub fn status(&self) -> tokio::sync::watch::Receiver<ServiceStatus> {
        self.status.clone()
    }

    pub fn search_index_complete(&self) -> tokio::sync::watch::Receiver<bool> {
        self.search_index_complete.clone()
    }

    pub fn send(&self, command: Command) {
        let queued =
            QueuedCommand::capture(&read_lock(&self.workspace, "active workspace"), command);
        if let Err(error) = self.sender.try_send(queued) {
            let (command, message) = match error {
                mpsc::error::TrySendError::Full(command) => (
                    command,
                    "Panda Reader is busy; the command queue is full".to_owned(),
                ),
                mpsc::error::TrySendError::Closed(command) => (
                    command,
                    "Panda Reader background services are unavailable".to_owned(),
                ),
            };
            command.command.reject(message);
        }
    }

    pub fn cancel_article_work(&self, article_id: i64) {
        let workspace = read_lock(&self.workspace, "active workspace").clone();
        cancel_article_work(&self.article_work_cancellations, &workspace, article_id);
    }

    pub fn set_workspace(&self, workspace: &str) {
        *write_lock(&self.workspace, "active workspace") = workspace.to_owned();
    }

    pub fn set_detailed_sync_logging(&self, enabled: bool) {
        self.detailed_sync_logging.store(enabled, Ordering::Relaxed);
    }

    pub fn set_article_fetch_network(&self, network: super::ArticleFetchNetwork) {
        *write_lock(&self.article_fetch_network, "article fetch network") = network;
    }

    pub fn set_log_retention_days(&self, days: u16) {
        diagnostics::set_log_retention_days(days, &self.database_path);
    }
}

#[derive(Clone)]
pub struct WorkerState {
    pub path: PathBuf,
    pub provider_settings_path: PathBuf,
    pub translator_path: PathBuf,
    pub database: DbWriter,
    pub plugin_dir: PathBuf,
    pub plugin_registry: Arc<RwLock<Arc<PluginRegistry>>>,
    plugin_operations: Arc<Mutex<()>>,
    pub provider_settings: Arc<RwLock<ProviderSettingsMap>>,
    pub detailed_sync_logging: Arc<AtomicBool>,
    pub article_fetch_network: Arc<RwLock<super::ArticleFetchNetwork>>,
    pub body_cache: Arc<Mutex<RenderCache>>,
    pub title_translation_attempted: Arc<Mutex<HashMap<String, std::time::Instant>>>,
    pub provider_connection_generations: Arc<Mutex<HashMap<ProviderKind, u64>>>,
    pub translation_jobs: Arc<
        Mutex<
            HashMap<
                TranslationJobKey,
                Vec<(
                    oneshot::Sender<Result<panda_core::PreparedArticle, String>>,
                    Option<tokio::sync::mpsc::UnboundedSender<panda_core::PreparedArticle>>,
                )>,
            >,
        >,
    >,
    pub(super) latest_translation: Arc<Mutex<HashMap<(String, i64), TranslationJobKey>>>,
    pub(super) article_work_cancellations: ArticleWorkCancellations,
}

pub(super) fn remote_mark_lock(workspace: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    lock_mutex(locks, "remote mark serialization")
        .entry(workspace.to_owned())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn load_plugin_registry(plugin_dir: &std::path::Path) -> PluginRegistry {
    match read_plugin_settings(plugin_dir) {
        Ok(settings) => PluginRegistry::load(plugin_dir, &settings, 0),
        Err(error) => {
            eprintln!("could not read plugin settings; user plugins disabled: {error:#}");
            let mut registry = PluginRegistry::load(plugin_dir, &PluginSettings::default(), 0);
            for plugin in registry
                .plugins()
                .into_iter()
                .filter(|plugin| !plugin.bundled)
            {
                let _ = registry.set_enabled(&plugin.manifest.id, false);
            }
            registry
        }
    }
}

fn read_plugin_settings(plugin_dir: &std::path::Path) -> anyhow::Result<PluginSettings> {
    let path = plugin_dir.join("settings.json");
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("parse plugin settings"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(PluginSettings::default()),
        Err(error) => Err(error).context("read plugin settings"),
    }
}

impl WorkerState {
    pub fn provider_kind_for(&self, workspace: &str) -> Option<ProviderKind> {
        match workspace {
            "provider:miniflux" => Some(ProviderKind::Miniflux),
            "provider:freshrss" => Some(ProviderKind::FreshRss),
            _ => None,
        }
    }

    pub fn provider_settings(&self, kind: ProviderKind) -> Option<ProviderSettings> {
        read_lock(&self.provider_settings, "provider settings")
            .get(&kind)
            .cloned()
    }

    pub(super) fn save_provider_settings(
        &self,
        values: &ProviderSettingsMap,
    ) -> anyhow::Result<()> {
        save_settings(&self.provider_settings_path, values)
    }

    fn plugin_settings(&self) -> anyhow::Result<PluginSettings> {
        read_plugin_settings(&self.plugin_dir)
    }

    fn save_plugin_settings(&self, settings: &PluginSettings) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.plugin_dir)?;
        let path = self.plugin_dir.join("settings.json");
        let temp = tempfile::NamedTempFile::new_in(&self.plugin_dir)?;
        serde_json::to_writer_pretty(temp.as_file(), settings)?;
        temp.as_file().sync_all()?;
        temp.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    pub(super) fn plugin_list(&self) -> anyhow::Result<Vec<PluginSummary>> {
        Ok(read_lock(&self.plugin_registry, "plugin registry").plugins())
    }

    pub(super) fn reload_plugins(&self) -> anyhow::Result<Vec<PluginSummary>> {
        let _operation = lock_mutex(&self.plugin_operations, "plugin operations");
        Ok(self.reload_plugins_locked(&self.plugin_settings()?))
    }

    fn reload_plugins_locked(&self, settings: &PluginSettings) -> Vec<PluginSummary> {
        let generation = read_lock(&self.plugin_registry, "plugin registry")
            .generation()
            .wrapping_add(1);
        let next = PluginRegistry::load(&self.plugin_dir, settings, generation);
        let plugins = next.plugins();
        *write_lock(&self.plugin_registry, "plugin registry") = Arc::new(next);
        RenderCache::lock(&self.body_cache).clear();
        plugins
    }

    pub(super) fn set_plugin_enabled(
        &self,
        id: &str,
        enabled: bool,
    ) -> anyhow::Result<Vec<PluginSummary>> {
        let _operation = lock_mutex(&self.plugin_operations, "plugin operations");
        let mut settings = self.plugin_settings()?;
        settings.set_enabled(id, enabled);
        self.save_plugin_settings(&settings)?;
        Ok(self.reload_plugins_locked(&settings))
    }

    pub(super) fn remove_plugin(&self, id: &str) -> anyhow::Result<Vec<PluginSummary>> {
        let _operation = lock_mutex(&self.plugin_operations, "plugin operations");
        let mut settings = self.plugin_settings()?;
        PluginRegistry::remove_user_plugin(&self.plugin_dir, id)?;
        settings.remove(id);
        let saved = self.save_plugin_settings(&settings);
        let plugins = self.reload_plugins_locked(&settings);
        saved.map(|()| plugins)
    }
}

pub(super) fn import_plugin(
    source: String,
    reply: oneshot::Sender<Result<Vec<PluginSummary>, String>>,
    state: &WorkerState,
) {
    let state = state.clone();
    long_job(reply, move |runtime| {
        (|| -> anyhow::Result<Vec<PluginSummary>> {
            let source = source.trim();
            if source.is_empty() {
                bail!("enter a plugin folder path, ZIP path, or HTTPS ZIP URL");
            }
            let remote_source = source
                .get(..8)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
                || source
                    .get(..7)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"));
            let archive = if remote_source {
                Some(runtime.block_on(download_plugin_file(source, MAX_PLUGIN_DOWNLOAD_BYTES))?)
            } else {
                None
            };
            // Only serialize changes to the installed files and registry.
            let _operation = lock_mutex(&state.plugin_operations, "plugin operations");
            let settings = state.plugin_settings()?;
            if let Some(bytes) = archive {
                PluginRegistry::install_archive(&bytes, &state.plugin_dir)?;
            } else {
                let path = PathBuf::from(source);
                if path.is_dir() {
                    PluginRegistry::install_directory(&path, &state.plugin_dir)?;
                } else if path.is_file()
                    && path
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
                {
                    PluginRegistry::install_archive_file(&path, &state.plugin_dir)?;
                } else {
                    bail!("select a plugin folder, a .zip archive, or an HTTPS .zip URL");
                }
            }

            Ok(state.reload_plugins_locked(&settings))
        })()
        .map_err(|error| format!("{error:#}"))
    });
}

pub(super) fn community_plugin_catalog(
    reply: oneshot::Sender<Result<Vec<CommunityPlugin>, String>>,
) {
    long_job(reply, move |runtime| {
        load_community_catalog(runtime)
            .map(|catalog| catalog.plugins)
            .map_err(|error| format!("{error:#}"))
    });
}

pub(super) fn install_community_plugin(
    id: String,
    reply: oneshot::Sender<Result<Vec<PluginSummary>, String>>,
    state: &WorkerState,
) {
    let state = state.clone();
    long_job(reply, move |runtime| {
        (|| -> anyhow::Result<Vec<PluginSummary>> {
            let catalog = load_community_catalog(runtime)?;
            let plugin = catalog
                .plugins
                .iter()
                .find(|plugin| plugin.id == id)
                .with_context(|| format!("community plugin {id} is not in the catalog"))?;
            let app_version = semver::Version::parse(env!("CARGO_PKG_VERSION"))?;
            if semver::Version::parse(&plugin.min_app_version)? > app_version {
                bail!(
                    "{} requires Panda Reader {}, but this app is {}",
                    plugin.name,
                    plugin.min_app_version,
                    app_version
                );
            }
            if plugin.api_version != 1 {
                bail!("{} requires an unsupported plugin API version", plugin.name);
            }
            let manifest_file = plugin.files.get("manifest.toml").unwrap();
            let payload_file = plugin.files.get(plugin.payload_name()).unwrap();
            let manifest_bytes = community_plugin_file(
                runtime,
                plugin,
                "manifest.toml",
                &manifest_file.url,
                MAX_PLUGIN_MANIFEST_BYTES,
            )?;
            let payload_bytes = community_plugin_file(
                runtime,
                plugin,
                plugin.payload_name(),
                &payload_file.url,
                MAX_PLUGIN_DOWNLOAD_BYTES,
            )?;
            let _operation = lock_mutex(&state.plugin_operations, "plugin operations");
            let settings = state.plugin_settings()?;
            let incoming_version = semver::Version::parse(&plugin.version)?;
            let installed = read_lock(&state.plugin_registry, "plugin registry").plugins();
            if installed.iter().any(|current| {
                current.manifest.id == plugin.id
                    && semver::Version::parse(&current.manifest.version)
                        .is_ok_and(|version| version > incoming_version)
            }) {
                bail!("a newer version of {} is already installed", plugin.name);
            }
            PluginRegistry::install_community_plugin(
                plugin,
                &manifest_bytes,
                &payload_bytes,
                &state.plugin_dir,
            )?;

            Ok(state.reload_plugins_locked(&settings))
        })()
        .map_err(|error| format!("{error:#}"))
    });
}

fn load_community_catalog(runtime: &tokio::runtime::Runtime) -> anyhow::Result<CommunityCatalog> {
    if cfg!(debug_assertions) {
        let local_catalog =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/community/index.json");
        if local_catalog.is_file() {
            let bytes = read_local_community_file(&local_catalog, MAX_PLUGIN_CATALOG_BYTES)
                .context("read local community catalog")?;
            return CommunityCatalog::parse(&bytes);
        }
    }
    let bytes = runtime.block_on(download_plugin_file(
        COMMUNITY_PLUGIN_CATALOG_URL,
        MAX_PLUGIN_CATALOG_BYTES,
    ))?;
    CommunityCatalog::parse(&bytes)
}

fn community_plugin_file(
    runtime: &tokio::runtime::Runtime,
    plugin: &CommunityPlugin,
    file_name: &str,
    url: &str,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    if cfg!(debug_assertions) {
        let local_file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins/community")
            .join(&plugin.id)
            .join(file_name);
        if local_file.is_file() {
            return read_local_community_file(&local_file, max_bytes)
                .context("read local community plugin file");
        }
    }
    runtime.block_on(download_plugin_file(url, max_bytes))
}

fn read_local_community_file(path: &std::path::Path, max_bytes: usize) -> anyhow::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= max_bytes,
        "community plugin file exceeds its size limit"
    );
    if path
        .extension()
        .is_some_and(|extension| extension == "toml")
    {
        // Match the catalog generator's LF normalization for Windows checkouts.
        // Downloaded bytes and binary payloads are always verified as received.
        let text = std::str::from_utf8(&bytes).context("community plugin TOML is not UTF-8")?;
        if text.contains("\r\n") {
            return Ok(text.replace("\r\n", "\n").into_bytes());
        }
    }
    Ok(bytes)
}

async fn download_plugin_file(url: &str, max_bytes: usize) -> anyhow::Result<Vec<u8>> {
    let parsed = url::Url::parse(url).context("invalid community plugin download URL")?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        bail!("community plugin downloads must use HTTPS without credentials");
    }
    let redirect = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5
            || attempt.url().scheme() != "https"
            || !attempt.url().username().is_empty()
            || attempt.url().password().is_some()
        {
            attempt.error("plugin redirect exceeds the limit or uses an unsafe URL")
        } else {
            attempt.follow()
        }
    });
    let client = reqwest::Client::builder()
        .redirect(redirect)
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(concat!("PandaReader/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let mut response = client.get(parsed).send().await?.error_for_status()?;
    anyhow::ensure!(
        response.status().is_success(),
        "unexpected plugin download response: {}",
        response.status()
    );
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        bail!("community plugin download exceeds its size limit");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            bail!("community plugin download exceeds its size limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

const MAX_PLUGIN_MANIFEST_BYTES: usize = 64 * 1024;

fn panic_message(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

#[cfg(test)]
mod article_cancellation_tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_an_article_notifies_all_running_tasks_for_that_workspace() {
        let cancellations = Arc::new(Mutex::new(HashMap::new()));
        let (first_id, mut first) = register_article_work(&cancellations, "local", 7);
        let (second_id, mut second) = register_article_work(&cancellations, "local", 7);
        let (_, other_workspace) = register_article_work(&cancellations, "provider:miniflux", 7);

        cancel_article_work(&cancellations, "local", 7);

        assert!(*first.borrow_and_update());
        assert!(*second.borrow_and_update());
        assert!(!*other_workspace.borrow());
        finish_article_work(&cancellations, "local", 7, first_id);
        finish_article_work(&cancellations, "local", 7, second_id);
        assert_eq!(lock_mutex(&cancellations, "test cancellations").len(), 1);
    }

    #[tokio::test]
    async fn provider_mark_flushes_share_a_workspace_serialization_lock() {
        let first = remote_mark_lock("provider:miniflux");
        let second = remote_mark_lock("provider:miniflux");
        let other = remote_mark_lock("provider:freshrss");
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &other));

        let guard = first.lock().await;
        let (started_tx, started_rx) = oneshot::channel();
        let (finished_tx, mut finished_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _ = started_tx.send(());
            let _guard = second.lock().await;
            let _ = finished_tx.send(());
        });
        started_rx.await.unwrap();
        assert!(matches!(
            finished_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop(guard);
        finished_rx.await.unwrap();
    }
}

#[cfg(test)]
mod community_file_tests {
    use super::*;

    #[test]
    fn invalid_settings_keep_user_plugins_inactive() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("plugins");
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins/community/community.wechat");
        let id = PluginRegistry::install_directory(&source, &root).unwrap();
        assert!(
            load_plugin_registry(&root)
                .plugins()
                .iter()
                .any(|plugin| { plugin.manifest.id == id && plugin.enabled })
        );
        let settings = root.join("settings.json");
        std::fs::write(&settings, b"{invalid").unwrap();
        assert!(read_plugin_settings(&root).is_err());
        let plugins = load_plugin_registry(&root).plugins();
        assert!(
            plugins
                .iter()
                .any(|plugin| plugin.manifest.id == id && !plugin.enabled)
        );
        assert!(
            plugins
                .iter()
                .any(|plugin| plugin.bundled && plugin.enabled)
        );
        assert_eq!(std::fs::read(settings).unwrap(), b"{invalid");
    }

    #[test]
    fn local_community_install_matches_catalog_from_crlf_checkout() {
        let directory = tempfile::tempdir().unwrap();
        let catalog =
            CommunityCatalog::parse(include_bytes!("../../../../plugins/community/index.json"))
                .unwrap();
        let plugin = catalog
            .plugins
            .iter()
            .find(|plugin| plugin.id == "community.wechat")
            .unwrap();
        let manifest = directory.path().join("manifest.toml");
        let rules = directory.path().join("rules.toml");
        let manifest_source =
            include_str!("../../../../plugins/community/community.wechat/manifest.toml");
        let rules_source =
            include_str!("../../../../plugins/community/community.wechat/rules.toml");
        let crlf = |value: &str| value.replace("\r\n", "\n").replace('\n', "\r\n");
        std::fs::write(&manifest, crlf(manifest_source)).unwrap();
        std::fs::write(&rules, crlf(rules_source)).unwrap();
        PluginRegistry::install_community_plugin(
            plugin,
            &read_local_community_file(&manifest, 64 * 1024).unwrap(),
            &read_local_community_file(&rules, 64 * 1024).unwrap(),
            &directory.path().join("installed"),
        )
        .unwrap();

        let binary = directory.path().join("plugin.wasm");
        std::fs::write(&binary, b"\0\r\n").unwrap();
        assert_eq!(read_local_community_file(&binary, 3).unwrap(), b"\0\r\n");
        assert!(read_local_community_file(&binary, 2).is_err());
    }
}

pub(super) fn lock_mutex<'a, T>(lock: &'a Mutex<T>, name: &str) -> MutexGuard<'a, T> {
    match lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            let guard = poisoned.into_inner();
            lock.clear_poison();
            eprintln!("recovered poisoned {name} mutex");
            guard
        }
    }
}

pub(super) fn read_lock<'a, T>(lock: &'a RwLock<T>, name: &str) -> RwLockReadGuard<'a, T> {
    match lock.read() {
        Ok(guard) => guard,
        Err(poisoned) => {
            let guard = poisoned.into_inner();
            lock.clear_poison();
            eprintln!("recovered poisoned {name} read lock");
            guard
        }
    }
}

pub(super) fn write_lock<'a, T>(lock: &'a RwLock<T>, name: &str) -> RwLockWriteGuard<'a, T> {
    match lock.write() {
        Ok(guard) => guard,
        Err(poisoned) => {
            let guard = poisoned.into_inner();
            lock.clear_poison();
            eprintln!("recovered poisoned {name} write lock");
            guard
        }
    }
}
