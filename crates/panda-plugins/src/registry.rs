use crate::{
    ArticleDocument, CommunityPlugin, PluginCapability, PluginKind, PluginManifest, PluginStage,
    catalog::install_verified,
    rules::{RuleSet, apply_rules_isolated_document},
    wasm,
};
use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Cursor, Read},
    path::Path,
    sync::{Mutex, MutexGuard},
};
use url::Url;
use zip::ZipArchive;

const API_VERSION: u32 = 1;
const MAX_PLUGIN_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_PLUGIN_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PLUGIN_ARCHIVE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PLUGIN_ARCHIVE_ENTRIES: usize = 64;
const BUILTIN_WIKI_CATEAT_MANIFEST: &str =
    include_str!("../../../plugins/builtin.wiki-cateat/manifest.toml");
const BUILTIN_WIKI_CATEAT_RULES: &str =
    include_str!("../../../plugins/builtin.wiki-cateat/rules.toml");

#[derive(Clone, Debug)]
pub struct PluginSummary {
    pub manifest: PluginManifest,
    pub enabled: bool,
    pub bundled: bool,
    pub content_hash: String,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PluginDiagnostic {
    pub plugin_id: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct PluginSettings {
    #[serde(default)]
    disabled: HashSet<String>,
}

impl PluginSettings {
    pub fn set_enabled(&mut self, plugin_id: &str, enabled: bool) {
        if enabled {
            self.disabled.remove(plugin_id);
        } else {
            self.disabled.insert(plugin_id.to_owned());
        }
    }

    pub fn remove(&mut self, plugin_id: &str) {
        self.disabled.remove(plugin_id);
    }
}

#[derive(Clone, Debug)]
pub struct PluginResult<'a> {
    pub html: Cow<'a, str>,
    pub body_selected: bool,
    pub matched_plugins: Vec<(String, String)>,
    pub diagnostics: Vec<PluginDiagnostic>,
}

#[derive(Clone, Debug)]
pub struct UrlResolutionResult {
    pub url: String,
    pub matched_plugins: Vec<(String, String)>,
    pub diagnostics: Vec<PluginDiagnostic>,
}

/// Immutable registry snapshot. A job keeps one generation for its full run.
pub struct PluginRegistry {
    generation: u64,
    plugins: Vec<PluginEntry>,
    diagnostics: Vec<PluginDiagnostic>,
    runtime_errors: Mutex<HashMap<String, String>>,
}

struct PluginEntry {
    summary: PluginSummary,
    rules: Option<RuleSet>,
    wasm: Option<Vec<u8>>,
}

impl PluginRegistry {
    fn lock_runtime_errors(&self) -> MutexGuard<'_, HashMap<String, String>> {
        match self.runtime_errors.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                guard.clear();
                self.runtime_errors.clear_poison();
                eprintln!("plugin runtime error cache recovered after a panic");
                guard
            }
        }
    }

    pub fn empty() -> Self {
        Self {
            generation: 0,
            plugins: Vec::new(),
            diagnostics: Vec::new(),
            runtime_errors: Mutex::new(HashMap::new()),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Stable cache key covering the ordered manifests, plugin bytes, and enabled state.
    pub fn cache_key(&self) -> String {
        let mut hasher = Sha256::new();
        // Preserve the original startup key while keeping reload generations
        // out of the content identity: a reload alone changes no plugin bytes.
        hasher.update(0_u64.to_le_bytes());
        for plugin in &self.plugins {
            hasher.update(plugin.summary.manifest.id.as_bytes());
            hasher.update([0]);
            hasher.update(toml::to_string(&plugin.summary.manifest).unwrap_or_default());
            hasher.update([u8::from(plugin.summary.enabled)]);
            hasher.update(plugin.summary.content_hash.as_bytes());
            hasher.update([0xff]);
        }
        hex::encode(hasher.finalize())
    }

    /// Identify only the enabled plugins that can affect this document and stage.
    pub fn cache_key_for(&self, url: &str, stage: PluginStage) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"panda-matching-plugins-v1\0");
        if let Ok(url) = Url::parse(url)
            && let Some(host) = url.host_str()
        {
            for plugin in &self.plugins {
                let manifest = &plugin.summary.manifest;
                if plugin.summary.enabled
                    && manifest.stage == stage
                    && manifest_matches(manifest, host, &url)
                {
                    hasher.update(manifest.id.as_bytes());
                    hasher.update([0]);
                    hasher.update(toml::to_string(manifest).unwrap_or_default());
                    hasher.update(plugin.summary.content_hash.as_bytes());
                    hasher.update([0xff]);
                }
            }
        }
        hex::encode(hasher.finalize())
    }
    pub fn diagnostics(&self) -> &[PluginDiagnostic] {
        &self.diagnostics
    }
    pub fn plugins(&self) -> Vec<PluginSummary> {
        let errors = self.lock_runtime_errors();
        self.plugins
            .iter()
            .map(|entry| {
                let mut summary = entry.summary.clone();
                if let Some(error) = errors.get(&summary.manifest.id) {
                    summary.last_error = Some(error.clone());
                }
                summary
            })
            .collect()
    }

    pub fn load(root: &Path, settings: &PluginSettings, generation: u64) -> Self {
        let mut registry = Self {
            generation,
            plugins: vec![load_builtin_wiki_cateat(
                !settings.disabled.contains("builtin.wiki-cateat"),
            )],
            diagnostics: Vec::new(),
            runtime_errors: Mutex::new(HashMap::new()),
        };
        if root.join("manifest.toml").is_file() {
            match load_plugin(root, true) {
                Ok(mut plugin) => {
                    plugin.summary.enabled =
                        !settings.disabled.contains(&plugin.summary.manifest.id);
                    registry.plugins.push(plugin);
                }
                Err(error) => registry.diagnostics.push(PluginDiagnostic {
                    plugin_id: root
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    message: error.to_string(),
                }),
            }
            return registry;
        }
        let Ok(items) = fs::read_dir(root) else {
            return registry;
        };
        // Snapshot the directory listing before recovery creates any entries.
        for item in items.flatten().collect::<Vec<_>>() {
            if !item.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let mut directory = item.path();
            let folder_name = item.file_name().to_string_lossy().to_string();
            if let Some(id) = folder_name.strip_prefix('.') {
                if let Some(id) = id.strip_suffix(".backup")
                    && validate_plugin_id(id).is_ok()
                {
                    let destination = root.join(id);
                    if !destination.exists() {
                        if let Err(error) = restore_plugin_backup(id, &directory, &destination) {
                            registry.diagnostics.push(PluginDiagnostic {
                                plugin_id: id.to_owned(),
                                message: format!(
                                    "could not recover interrupted plugin update: {error:#}"
                                ),
                            });
                            continue;
                        }
                        directory = destination;
                    } else {
                        continue;
                    }
                } else {
                    // An interrupted install may leave an uncommitted staging
                    // directory. Only the previous committed backup is recoverable.
                    continue;
                }
            }
            match load_plugin(&directory, true) {
                Ok(plugin) => {
                    let mut plugin = plugin;
                    plugin.summary.enabled =
                        !settings.disabled.contains(&plugin.summary.manifest.id);
                    if registry
                        .plugins
                        .iter()
                        .any(|loaded| loaded.summary.manifest.id == plugin.summary.manifest.id)
                    {
                        registry.diagnostics.push(PluginDiagnostic {
                            plugin_id: plugin.summary.manifest.id,
                            message: "plugin ID conflicts with an existing plugin".into(),
                        });
                    } else {
                        registry.plugins.push(plugin);
                    }
                }
                Err(error) => registry.diagnostics.push(PluginDiagnostic {
                    plugin_id: folder_name,
                    message: error.to_string(),
                }),
            }
        }
        registry.plugins.sort_by(|a, b| {
            b.summary
                .manifest
                .priority
                .cmp(&a.summary.manifest.priority)
                .then_with(|| a.summary.manifest.id.cmp(&b.summary.manifest.id))
        });
        registry
    }

    pub fn process<'a>(
        &self,
        source: &'a str,
        url: &str,
        title: &str,
        stage: PluginStage,
    ) -> PluginResult<'a> {
        let mut output = PluginResult {
            html: Cow::Borrowed(source),
            body_selected: false,
            matched_plugins: Vec::new(),
            diagnostics: Vec::new(),
        };
        let Some(parsed_url) = Url::parse(url).ok() else {
            return output;
        };
        let Some(host) = parsed_url.host_str() else {
            return output;
        };
        let mut rule_document: Option<ArticleDocument> = None;
        for plugin in &self.plugins {
            let manifest = &plugin.summary.manifest;
            if !plugin.summary.enabled
                || manifest.stage != stage
                || !manifest_matches(manifest, host, &parsed_url)
            {
                continue;
            }
            let applied = match manifest.kind {
                PluginKind::Rules => {
                    let Some(rules) = plugin.rules.as_ref() else {
                        output.diagnostics.push(PluginDiagnostic {
                            plugin_id: manifest.id.clone(),
                            message: "rules file was not loaded".into(),
                        });
                        continue;
                    };
                    let mut document = match &rule_document {
                        Some(document) => document.clone(),
                        None => match ArticleDocument::parse(output.html.as_ref()) {
                            Ok(document) => document,
                            Err(error) => {
                                output.diagnostics.push(PluginDiagnostic {
                                    plugin_id: manifest.id.clone(),
                                    message: format!("{error:#}"),
                                });
                                continue;
                            }
                        },
                    };
                    let selected_body = rules.selects_body();
                    match apply_rules_isolated_document(&mut document, rules) {
                        Ok(Some(html)) => {
                            rule_document = Some(document);
                            Ok(Some((html, selected_body)))
                        }
                        Ok(None) => {
                            rule_document = Some(document);
                            Ok(None)
                        }
                        Err(error) => Err(error),
                    }
                }
                PluginKind::Wasm => {
                    let document = match &rule_document {
                        Some(document) => document.clone(),
                        None => match ArticleDocument::parse(output.html.as_ref()) {
                            Ok(document) => document,
                            Err(error) => {
                                output.diagnostics.push(PluginDiagnostic {
                                    plugin_id: manifest.id.clone(),
                                    message: format!("{error:#}"),
                                });
                                continue;
                            }
                        },
                    };
                    let processed = plugin
                        .wasm
                        .as_deref()
                        .context("Wasm module was not loaded")
                        .and_then(|bytes| {
                            wasm::process(
                                bytes,
                                &plugin.summary.content_hash,
                                document,
                                title,
                                url,
                                stage,
                                &manifest.capabilities,
                            )
                        });
                    match processed {
                        Ok(Some((html, selected_body, document))) => {
                            rule_document = Some(document);
                            Ok(Some((html, selected_body)))
                        }
                        Ok(None) => Ok(None),
                        Err(error) => Err(error),
                    }
                }
            };
            match applied {
                Ok(result) => {
                    self.lock_runtime_errors().remove(&manifest.id);
                    if let Some((html, selected_body)) = result {
                        if html != output.html.as_ref() || selected_body {
                            output.html = Cow::Owned(html);
                            output.body_selected |= selected_body;
                            output
                                .matched_plugins
                                .push((manifest.id.clone(), plugin.summary.content_hash.clone()));
                        }
                    }
                }
                Err(error) => {
                    let message = format!("{error:#}");
                    self.lock_runtime_errors()
                        .insert(manifest.id.clone(), message.clone());
                    output.diagnostics.push(PluginDiagnostic {
                        plugin_id: manifest.id.clone(),
                        message,
                    });
                }
            }
        }
        output
    }

    /// Run pre-fetch URL resolver plugins. Network access remains a host service and
    /// each Wasm plugin can only contact hosts explicitly declared in its manifest.
    pub fn resolve_article_url(&self, source_url: &str) -> UrlResolutionResult {
        let mut output = UrlResolutionResult {
            url: source_url.to_owned(),
            matched_plugins: Vec::new(),
            diagnostics: Vec::new(),
        };
        let Ok(parsed_url) = Url::parse(source_url) else {
            return output;
        };
        let Some(host) = parsed_url.host_str() else {
            return output;
        };
        for plugin in &self.plugins {
            let manifest = &plugin.summary.manifest;
            if !plugin.summary.enabled
                || manifest.stage != PluginStage::ResolveUrl
                || !manifest_matches(manifest, host, &parsed_url)
            {
                continue;
            }
            if manifest.kind != PluginKind::Wasm {
                output.diagnostics.push(PluginDiagnostic {
                    plugin_id: manifest.id.clone(),
                    message: "URL resolver plugins must use the Wasm kind".into(),
                });
                continue;
            }
            let Some(bytes) = plugin.wasm.as_deref() else {
                output.diagnostics.push(PluginDiagnostic {
                    plugin_id: manifest.id.clone(),
                    message: "Wasm module was not loaded".into(),
                });
                continue;
            };
            match wasm::resolve_url(
                bytes,
                &plugin.summary.content_hash,
                source_url,
                &manifest.capabilities,
                &manifest.network_hosts,
            ) {
                Ok(Some(resolved)) => {
                    output.url = resolved;
                    output
                        .matched_plugins
                        .push((manifest.id.clone(), plugin.summary.content_hash.clone()));
                    self.lock_runtime_errors().remove(&manifest.id);
                    break;
                }
                Ok(None) => {
                    self.lock_runtime_errors().remove(&manifest.id);
                }
                Err(error) => {
                    let message = format!("{error:#}");
                    self.lock_runtime_errors()
                        .insert(manifest.id.clone(), message.clone());
                    output.diagnostics.push(PluginDiagnostic {
                        plugin_id: manifest.id.clone(),
                        message,
                    });
                }
            }
        }
        output
    }

    pub fn set_enabled(&mut self, plugin_id: &str, enabled: bool) -> anyhow::Result<()> {
        let plugin = self
            .plugins
            .iter_mut()
            .find(|item| item.summary.manifest.id == plugin_id)
            .with_context(|| format!("unknown plugin ID: {plugin_id}"))?;
        plugin.summary.enabled = enabled;
        self.generation = self.generation.wrapping_add(1);
        Ok(())
    }

    pub fn install_directory(source: &Path, root: &Path) -> anyhow::Result<String> {
        let (manifest, manifest_bytes) = read_manifest(source)?;
        if manifest.id.starts_with("builtin.") {
            bail!("built-in plugin IDs cannot be imported");
        }
        let payload_name = payload_name(manifest.kind);
        let payload = read_bounded_file(&source.join(payload_name), MAX_PLUGIN_FILE_BYTES)
            .context("read plugin payload")?;
        fs::create_dir_all(root)?;
        let id = manifest.id;
        let destination = root.join(&id);
        let staging = root.join(format!(".{id}.staging"));
        let backup = root.join(format!(".{id}.backup"));
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        if backup.exists() {
            if destination.exists() {
                fs::remove_dir_all(&backup)?;
            } else {
                restore_plugin_backup(&id, &backup, &destination)?;
            }
        }
        fs::create_dir(&staging)?;
        // Stage the exact bytes read above. Ignore unrelated files in an import folder.
        fs::write(staging.join("manifest.toml"), manifest_bytes)?;
        fs::write(staging.join(payload_name), payload)?;
        load_plugin(&staging, true)?;
        if destination.exists() {
            fs::rename(&destination, &backup)?;
        }
        if let Err(error) = fs::rename(&staging, &destination) {
            if backup.exists() {
                let _ = fs::rename(&backup, &destination);
            }
            return Err(error.into());
        }
        if backup.exists() {
            if let Err(error) = fs::remove_dir_all(&backup) {
                // The new plugin is already active. Keep the backup for startup
                // cleanup and let the caller reload the registry successfully.
                eprintln!("updated plugin {id}, but could not remove its previous backup: {error}");
            }
        }
        Ok(id)
    }

    pub fn install_community_plugin(
        plugin: &CommunityPlugin,
        manifest_bytes: &[u8],
        payload_bytes: &[u8],
        root: &Path,
    ) -> anyhow::Result<String> {
        let staging = tempfile::tempdir().context("create community plugin staging directory")?;
        install_verified(staging.path(), manifest_bytes, payload_bytes, plugin)?;
        Self::install_directory(staging.path(), root)
    }

    pub fn install_archive(bytes: &[u8], root: &Path) -> anyhow::Result<String> {
        if bytes.len() > MAX_PLUGIN_ARCHIVE_BYTES {
            bail!("plugin archive exceeds the 8 MiB download limit");
        }
        let mut archive = ZipArchive::new(Cursor::new(bytes)).context("read plugin ZIP archive")?;
        if archive.len() > MAX_PLUGIN_ARCHIVE_ENTRIES {
            bail!("plugin archive contains more than 64 entries");
        }

        let mut manifest_path = None;
        let mut total_size = 0u64;
        for index in 0..archive.len() {
            let file = archive
                .by_index(index)
                .context("read plugin archive entry")?;
            let Some(path) = file.enclosed_name() else {
                bail!("plugin archive contains an unsafe path");
            };
            total_size = total_size.saturating_add(file.size());
            if total_size > MAX_PLUGIN_ARCHIVE_BYTES as u64 {
                bail!("plugin archive expands beyond the 8 MiB processing limit");
            }
            if !file.is_dir() && path.file_name().is_some_and(|name| name == "manifest.toml") {
                if manifest_path.replace(path).is_some() {
                    bail!("plugin archive contains more than one manifest.toml");
                }
            }
        }
        let manifest_path = manifest_path.context("plugin archive has no manifest.toml")?;
        let directory = manifest_path.parent().unwrap_or_else(|| Path::new(""));
        let staging = tempfile::tempdir().context("create temporary plugin import directory")?;

        for name in ["manifest.toml", "rules.toml", "plugin.wasm"] {
            let expected_path = directory.join(name);
            let mut matched_index = None;
            for index in 0..archive.len() {
                let file = archive
                    .by_index(index)
                    .context("read plugin archive entry")?;
                if file.enclosed_name().as_deref() == Some(expected_path.as_path()) {
                    if matched_index.replace(index).is_some() {
                        bail!("plugin archive contains duplicate {name} files");
                    }
                }
            }
            let Some(index) = matched_index else {
                continue;
            };
            let mut file = archive.by_index(index).context("read plugin payload")?;
            let max_size = if name == "manifest.toml" {
                64 * 1024
            } else {
                MAX_PLUGIN_FILE_BYTES as usize
            };
            if file.size() > max_size as u64 {
                bail!("plugin archive entry {name} exceeds its size limit");
            }
            let mut content = Vec::with_capacity(file.size() as usize);
            file.by_ref()
                .take(max_size as u64 + 1)
                .read_to_end(&mut content)
                .context("decompress plugin archive entry")?;
            if content.len() > max_size {
                bail!("plugin archive entry {name} exceeds its size limit");
            }
            fs::write(staging.path().join(name), content)
                .with_context(|| format!("stage plugin archive entry {name}"))?;
        }
        Self::install_directory(staging.path(), root)
    }

    pub fn install_archive_file(path: &Path, root: &Path) -> anyhow::Result<String> {
        let bytes = read_bounded_file(path, MAX_PLUGIN_ARCHIVE_BYTES as u64)
            .context("read plugin ZIP archive")?;
        Self::install_archive(&bytes, root)
    }

    pub fn remove_user_plugin(root: &Path, plugin_id: &str) -> anyhow::Result<()> {
        validate_plugin_id(plugin_id)?;
        let backup = root.join(format!(".{plugin_id}.backup"));
        if backup.exists() {
            fs::remove_dir_all(backup)?;
        }
        let directory = root.join(plugin_id);
        if directory.exists() {
            fs::remove_dir_all(directory)?;
        }
        Ok(())
    }
}

fn restore_plugin_backup(id: &str, backup: &Path, destination: &Path) -> anyhow::Result<()> {
    let plugin = load_plugin(backup, true)?;
    if plugin.summary.manifest.id != id {
        bail!("plugin backup ID does not match its directory");
    }
    fs::rename(backup, destination)?;
    Ok(())
}

fn load_builtin_wiki_cateat(enabled: bool) -> PluginEntry {
    let manifest: PluginManifest = toml::from_str(BUILTIN_WIKI_CATEAT_MANIFEST)
        .expect("bundled wiki.cateat plugin manifest is valid");
    let rules: RuleSet = toml::from_str(BUILTIN_WIKI_CATEAT_RULES)
        .expect("bundled wiki.cateat plugin rules are valid");
    rules
        .validate()
        .expect("bundled wiki.cateat plugin rules pass validation");
    let mut hasher = Sha256::new();
    hasher.update(BUILTIN_WIKI_CATEAT_MANIFEST.as_bytes());
    hasher.update(BUILTIN_WIKI_CATEAT_RULES.as_bytes());
    PluginEntry {
        summary: PluginSummary {
            manifest,
            enabled,
            bundled: true,
            content_hash: hex::encode(hasher.finalize()),
            last_error: None,
        },
        rules: Some(rules),
        wasm: None,
    }
}

impl Default for PluginRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

fn read_bounded_file(path: &Path, limit: u64) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        fs::metadata(path)?.is_file(),
        "plugin input must be a regular file"
    );
    let file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    anyhow::ensure!(metadata.is_file(), "plugin input must be a regular file");
    anyhow::ensure!(
        metadata.len() <= limit,
        "plugin file exceeds its {limit}-byte size limit"
    );
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= limit,
        "plugin file exceeds its {limit}-byte size limit"
    );
    Ok(bytes)
}

fn read_manifest(root: &Path) -> anyhow::Result<(PluginManifest, Vec<u8>)> {
    let manifest_bytes = read_bounded_file(&root.join("manifest.toml"), MAX_PLUGIN_MANIFEST_BYTES)
        .context("read manifest.toml")?;
    let manifest_text =
        std::str::from_utf8(&manifest_bytes).context("manifest.toml is not UTF-8")?;
    let manifest: PluginManifest = toml::from_str(manifest_text).context("parse manifest.toml")?;
    validate_manifest(&manifest)?;
    Ok((manifest, manifest_bytes))
}

fn payload_name(kind: PluginKind) -> &'static str {
    match kind {
        PluginKind::Rules => "rules.toml",
        PluginKind::Wasm => "plugin.wasm",
    }
}

fn load_plugin(root: &Path, enabled: bool) -> anyhow::Result<PluginEntry> {
    let (manifest, manifest_bytes) = read_manifest(root)?;
    let payload = read_bounded_file(
        &root.join(payload_name(manifest.kind)),
        MAX_PLUGIN_FILE_BYTES,
    )
    .context("read plugin payload")?;
    let mut plugin_hash = Sha256::new();
    plugin_hash.update(&manifest_bytes);
    plugin_hash.update(&payload);
    let content_hash = hex::encode(plugin_hash.finalize());
    let rules = if manifest.kind == PluginKind::Rules {
        let rules_text = std::str::from_utf8(&payload).context("rules.toml is not UTF-8")?;
        let rules: RuleSet = toml::from_str(rules_text).context("parse rules.toml")?;
        rules.validate()?;
        let needs_read = !rules.rules.is_empty();
        let needs_write = !rules.rules.is_empty();
        if needs_read
            && !manifest
                .capabilities
                .contains(&PluginCapability::DocumentRead)
        {
            bail!("rules which query the document must declare document.read");
        }
        if needs_write
            && !manifest
                .capabilities
                .contains(&PluginCapability::DocumentWrite)
        {
            bail!("rules which edit the document must declare document.write");
        }
        Some(rules)
    } else {
        None
    };
    let wasm = (manifest.kind == PluginKind::Wasm).then_some(payload);
    Ok(PluginEntry {
        summary: PluginSummary {
            manifest,
            enabled,
            bundled: false,
            content_hash,
            last_error: None,
        },
        rules,
        wasm,
    })
}

fn validate_manifest(manifest: &PluginManifest) -> anyhow::Result<()> {
    validate_plugin_id(&manifest.id)?;
    if manifest.id.starts_with("builtin.") {
        bail!("the `builtin.` ID namespace is reserved");
    }
    if manifest.api_version != API_VERSION {
        bail!("unsupported plugin API version");
    }
    if manifest.name.trim().is_empty()
        || manifest.version.trim().is_empty()
        || manifest.domains.is_empty()
    {
        bail!("manifest requires name, version, and at least one domain");
    }
    for domain in &manifest.domains {
        if !valid_domain_pattern(domain) {
            bail!("invalid plugin domain pattern: {domain}");
        }
    }
    for domain in &manifest.network_hosts {
        if !valid_network_host(domain) {
            bail!("invalid network host pattern: {domain}");
        }
    }
    if manifest
        .capabilities
        .contains(&PluginCapability::NetworkRequest)
        != !manifest.network_hosts.is_empty()
    {
        bail!("network.request requires an explicit non-empty network_hosts list");
    }
    if manifest
        .capabilities
        .contains(&PluginCapability::NetworkRequest)
        && manifest.stage != PluginStage::ResolveUrl
    {
        bail!("network.request is only available to URL resolver plugins");
    }
    if manifest.stage == PluginStage::ResolveUrl
        && (manifest.kind != PluginKind::Wasm
            || !manifest
                .capabilities
                .contains(&PluginCapability::ArticleUrlWrite))
    {
        bail!("URL resolver plugins must be Wasm and declare article.url.write");
    }
    if manifest.stage != PluginStage::ResolveUrl
        && manifest
            .capabilities
            .contains(&PluginCapability::ArticleUrlWrite)
    {
        bail!("article.url.write is only available to URL resolver plugins");
    }
    if manifest
        .path_prefixes
        .iter()
        .any(|path| !path.starts_with('/'))
    {
        bail!("path prefixes must start with `/`");
    }
    Ok(())
}

fn valid_domain_pattern(domain: &str) -> bool {
    let bare = domain.strip_prefix("*.").unwrap_or(domain);
    !bare.is_empty()
        && !bare.contains(['/', ':', '@', '*'])
        && Url::parse(&format!("https://{bare}/")).is_ok_and(|url| {
            url.host_str()
                .is_some_and(|host| host.eq_ignore_ascii_case(bare))
                && url.path() == "/"
        })
}

fn valid_network_host(domain: &str) -> bool {
    if domain.starts_with("*.") || !valid_domain_pattern(domain) {
        return false;
    }
    let Ok(url) = Url::parse(&format!("https://{domain}/")) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    host.parse::<std::net::IpAddr>().is_err()
        && !host.eq_ignore_ascii_case("localhost")
        && !host.to_ascii_lowercase().ends_with(".localhost")
        && !host.to_ascii_lowercase().ends_with(".local")
        && !host.to_ascii_lowercase().ends_with(".internal")
}

fn validate_plugin_id(id: &str) -> anyhow::Result<()> {
    if id.is_empty()
        || id.len() > 96
        || id.starts_with('.')
        || id.ends_with('.')
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        bail!(
            "plugin ID may contain only letters, digits, `.`, `-`, and `_`, and cannot start or end with a dot"
        );
    }
    Ok(())
}

fn manifest_matches(manifest: &PluginManifest, host: &str, url: &Url) -> bool {
    let host_matches = manifest
        .domains
        .iter()
        .any(|pattern| match pattern.strip_prefix("*.") {
            Some(domain) => {
                host.eq_ignore_ascii_case(domain)
                    || host
                        .strip_suffix(domain)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            }
            None => host.eq_ignore_ascii_case(pattern),
        });
    host_matches
        && (manifest.path_prefixes.is_empty()
            || manifest
                .path_prefixes
                .iter()
                .any(|prefix| url.path().starts_with(prefix)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reload_generation_does_not_change_content_key() {
        let temp = tempfile::tempdir().unwrap();
        let first = PluginRegistry::load(temp.path(), &PluginSettings::default(), 0);
        let reloaded = PluginRegistry::load(temp.path(), &PluginSettings::default(), 9);
        assert_eq!(first.cache_key(), reloaded.cache_key());
    }

    #[test]
    fn network_hosts_must_be_explicit_public_dns_names() {
        assert!(valid_network_host("news.google.com"));
        assert!(!valid_network_host("*.google.com"));
        assert!(!valid_network_host("127.0.0.1"));
        assert!(!valid_network_host("localhost"));
        assert!(!valid_network_host("service.internal"));
    }

    #[test]
    fn loads_rules_matches_root_and_subdomains_and_respects_disable_state() {
        let temp = tempfile::tempdir().unwrap();
        let plugin = temp.path().join("example.cleanup");
        fs::create_dir(&plugin).unwrap();
        fs::write(
            plugin.join("manifest.toml"),
            r#"
id = "example.cleanup"
name = "Example cleanup"
version = "1.0.0"
api_version = 1
kind = "rules"
domains = ["*.example.com"]
stage = "cleanup"
priority = 10
capabilities = ["document_read", "document_write"]
"#,
        )
        .unwrap();
        fs::write(
            plugin.join("rules.toml"),
            "[[rules]]\nop = \"remove\"\nselector = \".ad\"\n",
        )
        .unwrap();

        let registry = PluginRegistry::load(temp.path(), &PluginSettings::default(), 1);
        assert!(
            registry
                .process(
                    "<p>Keep</p><aside class='ad'>Remove</aside>",
                    "https://example.com/story",
                    "Title",
                    PluginStage::Cleanup,
                )
                .html
                .contains("Keep")
        );
        let result = registry.process(
            "<p>Keep</p><aside class='ad'>Remove</aside>",
            "https://news.example.com/story",
            "Title",
            PluginStage::Cleanup,
        );
        assert!(!result.html.contains("Remove"));
        assert!(result.diagnostics.is_empty());

        let mut settings = PluginSettings::default();
        settings.set_enabled("example.cleanup", false);
        let disabled = PluginRegistry::load(temp.path(), &settings, 2);
        assert_eq!(
            registry.cache_key_for("https://unrelated.org/story", PluginStage::Cleanup),
            disabled.cache_key_for("https://unrelated.org/story", PluginStage::Cleanup)
        );
        assert_ne!(
            registry.cache_key_for("https://example.com/story", PluginStage::Cleanup),
            disabled.cache_key_for("https://example.com/story", PluginStage::Cleanup)
        );
        assert!(
            disabled
                .process(
                    "<aside class='ad'>Keep</aside>",
                    "https://news.example.com/story",
                    "Title",
                    PluginStage::Cleanup,
                )
                .html
                .contains("Keep")
        );
    }

    #[test]
    fn directory_import_bounds_declared_files_and_ignores_extra_payloads() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let manifest = source.path().join("manifest.toml");
        let rules = source.path().join("rules.toml");
        fs::File::create(&manifest)
            .unwrap()
            .set_len(MAX_PLUGIN_MANIFEST_BYTES + 1)
            .unwrap();
        let error = PluginRegistry::install_directory(source.path(), root.path()).unwrap_err();
        assert!(format!("{error:#}").contains("size limit"));

        fs::write(
            &manifest,
            include_str!("../../../plugins/community/community.wechat/manifest.toml"),
        )
        .unwrap();
        fs::File::create(&rules)
            .unwrap()
            .set_len(MAX_PLUGIN_FILE_BYTES + 1)
            .unwrap();
        let error = PluginRegistry::install_directory(source.path(), root.path()).unwrap_err();
        assert!(format!("{error:#}").contains("size limit"));

        fs::write(
            rules,
            include_str!("../../../plugins/community/community.wechat/rules.toml"),
        )
        .unwrap();
        fs::File::create(source.path().join("plugin.wasm"))
            .unwrap()
            .set_len(MAX_PLUGIN_FILE_BYTES + 1)
            .unwrap();
        let id = PluginRegistry::install_directory(source.path(), root.path()).unwrap();
        assert!(!root.path().join(id).join("plugin.wasm").exists());
    }

    #[test]
    fn interrupted_install_restores_backup_and_never_loads_staging() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let id = "community.wechat";
        let backup = root.join(".community.wechat.backup");
        let staging = root.join(".community.wechat.staging");
        let installed = root.join(id);
        let manifest = include_str!("../../../plugins/community/community.wechat/manifest.toml");
        let rules = include_str!("../../../plugins/community/community.wechat/rules.toml");
        for directory in [&backup, &staging] {
            fs::create_dir(directory).unwrap();
            fs::write(directory.join("manifest.toml"), manifest).unwrap();
            fs::write(directory.join("rules.toml"), rules).unwrap();
        }
        let registry = PluginRegistry::load(root, &PluginSettings::default(), 1);
        assert!(installed.is_dir());
        assert!(!backup.exists());
        assert!(registry.diagnostics().is_empty());
        assert_eq!(
            registry
                .plugins()
                .iter()
                .filter(|plugin| plugin.manifest.id == id)
                .count(),
            1
        );

        // A backup left after successful replacement must not resurrect an
        // explicitly removed plugin the next time the registry loads.
        fs::create_dir(&backup).unwrap();
        fs::write(backup.join("manifest.toml"), manifest).unwrap();
        fs::write(backup.join("rules.toml"), rules).unwrap();
        PluginRegistry::remove_user_plugin(root, id).unwrap();
        assert!(
            PluginRegistry::load(root, &PluginSettings::default(), 2)
                .plugins()
                .iter()
                .all(|plugin| plugin.manifest.id != id)
        );
    }

    #[test]
    fn plugin_ids_cannot_escape_or_alias_install_directories() {
        for id in [".", "..", ".example", "example.", "../example"] {
            assert!(validate_plugin_id(id).is_err(), "{id}");
        }
        assert!(validate_plugin_id("community.example").is_ok());
    }

    #[test]
    fn installs_a_community_plugin_from_its_catalog_entry() {
        let catalog =
            crate::CommunityCatalog::parse(include_bytes!("../../../plugins/community/index.json"))
                .unwrap();
        let plugin = catalog
            .plugins
            .iter()
            .find(|plugin| plugin.id == "community.wechat")
            .unwrap();
        // Git checkouts may use CRLF on Windows while catalog hashes are
        // generated from LF-normalized repository contents.
        let manifest = include_bytes!("../../../plugins/community/community.wechat/manifest.toml");
        let manifest = String::from_utf8_lossy(manifest).replace("\r\n", "\n");
        let payload = include_bytes!("../../../plugins/community/community.wechat/rules.toml");
        let payload = String::from_utf8_lossy(payload).replace("\r\n", "\n");
        let temp = tempfile::tempdir().unwrap();
        PluginRegistry::install_community_plugin(
            plugin,
            manifest.as_bytes(),
            payload.as_bytes(),
            temp.path(),
        )
        .unwrap();

        let registry = PluginRegistry::load(temp.path(), &PluginSettings::default(), 1);
        let result = registry.process(
            "<article><p>Keep</p><img id='wx_img' src='/share.png'></article>",
            "https://mp.weixin.qq.com/s/example",
            "Title",
            PluginStage::Cleanup,
        );
        assert!(result.html.contains("Keep"));
        assert!(!result.html.contains("wx_img"));
    }
}
