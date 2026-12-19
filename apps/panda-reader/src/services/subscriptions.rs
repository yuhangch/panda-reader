use super::worker::{WorkerState, job, long_job, remote_mark_lock};
use futures::{StreamExt as _, stream};
use panda_providers::ProviderClient;
use panda_store::Store;
use std::collections::HashSet;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use tokio::sync::oneshot;

pub(super) fn add_feed(
    workspace: String,
    url: String,
    reply: oneshot::Sender<Result<(), String>>,
    state: &WorkerState,
) {
    let path = state.path.clone();
    let provider = state.provider_kind_for(&workspace);
    let config = provider.and_then(|kind| state.provider_settings(kind));
    let database = state.database.clone();
    let detailed_logging = state.detailed_sync_logging.clone();
    long_job(reply, move |runtime| {
        if let (Some(kind), Some(config)) = (provider, config) {
            let remote = ProviderClient::new(kind, &config).map_err(|e| e.to_string())?;
            runtime
                .block_on(remote.add_feed(&url))
                .map_err(|e| e.to_string())?;
            super::sync::sync_provider(
                &path,
                &workspace,
                &database,
                &remote,
                kind,
                &detailed_logging,
                runtime,
            )
            .map(|_| ())?;
        } else if provider.is_some() {
            return Err("Connect the selected provider before adding feeds".into());
        } else {
            let normalized = panda_store::normalize_http_url(&url).map_err(|e| e.to_string())?;
            let read = Store::open_read_workspace(&path, &workspace).map_err(|e| e.to_string())?;
            if !read.has_feed_url(&normalized).map_err(|e| e.to_string())? {
                let fetched = runtime
                    .block_on(super::feed_fetch::fetch_feed_data(&normalized, None, None))
                    .map_err(|e| e.to_string())?;
                let prepared =
                    Store::prepare_fetched_feed(&normalized, fetched).map_err(|e| e.to_string())?;
                database.write(workspace, move |store| {
                    store
                        .persist_prepared_feed(&normalized, None, prepared)
                        .map(|_| ())
                })?;
            }
        }
        Ok(())
    });
}

pub(super) fn remove_feed(
    workspace: String,
    id: i64,
    reply: oneshot::Sender<Result<(), String>>,
    state: &WorkerState,
) {
    let path = state.path.clone();
    let provider = state.provider_kind_for(&workspace);
    let config = provider.and_then(|kind| state.provider_settings(kind));
    let database = state.database.clone();
    long_job(reply, move |runtime| {
        if let (Some(kind), Some(config)) = (provider, config) {
            let remote = ProviderClient::new(kind, &config).map_err(|e| e.to_string())?;
            return runtime.block_on(async {
                let lock = remote_mark_lock(&workspace);
                let _guard = lock.lock().await;
                super::sync::verify_cached_provider_account(&path, &workspace, &remote, kind)
                    .await?;
                let remote_id = Store::open_read_workspace(&path, &workspace)
                    .and_then(|store| store.remote_feed_id(id))
                    .map_err(|error| error.to_string())?
                    .ok_or("Provider feed has no remote ID")?;
                remote
                    .remove_feed(remote_id)
                    .await
                    .map_err(|error| error.to_string())?;
                database.write(workspace, move |store| {
                    store.remove_feed(id).map_err(Into::into)
                })
            });
        } else if provider.is_some() {
            return Err("Connect the selected provider before removing feeds".into());
        }
        let (_, _, source) = Store::open_read_workspace(&path, &workspace)
            .and_then(|store| store.feed_removal_info(id))
            .map_err(|error| error.to_string())?;
        if source != "local" {
            return Err("Connect the matching provider before removing this feed".into());
        }
        database.write(workspace, move |store| {
            store.remove_feed(id).map_err(Into::into)
        })
    });
}

pub(super) fn update_feed(
    workspace: String,
    id: i64,
    title: String,
    folder: Option<String>,
    feed_url: String,
    auto_translate_titles: bool,
    reply: oneshot::Sender<Result<(), String>>,
    state: &WorkerState,
) {
    let database = state.database.clone();
    job(reply, move |_| {
        if workspace != "local" {
            return Err("Feed editing is currently available in local mode only".into());
        }
        database.write(workspace, move |store| {
            store.update_feed(
                id,
                &title,
                folder.as_deref(),
                &feed_url,
                auto_translate_titles,
            )
        })
    });
}

pub(super) fn set_feed_auto_translate_titles(
    workspace: String,
    id: i64,
    enabled: bool,
    reply: oneshot::Sender<Result<(), String>>,
    state: &WorkerState,
) {
    let database = state.database.clone();
    job(reply, move |_| {
        database.write(workspace, move |store| {
            store.set_feed_auto_translate_titles(id, enabled)
        })
    });
}

pub(super) fn reset_title_translation_cutoffs(
    workspace: String,
    reply: oneshot::Sender<Result<(), String>>,
    state: &WorkerState,
) {
    let database = state.database.clone();
    job(reply, move |_| {
        database.write(workspace, |store| {
            store.reset_auto_title_translation_cutoffs()
        })
    });
}

pub(super) fn import_opml(
    workspace: String,
    file: PathBuf,
    reply: oneshot::Sender<Result<usize, String>>,
    state: &WorkerState,
) {
    let path = state.path.clone();
    let provider = state.provider_kind_for(&workspace);
    let config = provider.and_then(|kind| state.provider_settings(kind));
    let database = state.database.clone();
    let detailed_logging = state.detailed_sync_logging.clone();
    long_job(reply, move |runtime| {
        let content = read_opml(&file).map_err(|error| format!("{error:#}"))?;
        if let (Some(kind), Some(config)) = (provider, config) {
            let remote = ProviderClient::new(kind, &config).map_err(|e| e.to_string())?;
            runtime
                .block_on(remote.import_opml(&content))
                .map_err(|e| e.to_string())?;
            super::sync::sync_provider(
                &path,
                &workspace,
                &database,
                &remote,
                kind,
                &detailed_logging,
                runtime,
            )
            .map(|outcome| outcome.saved)
        } else if provider.is_some() {
            Err("Connect the selected provider before importing subscriptions".into())
        } else {
            let entries = Store::parse_opml_feeds(&content).map_err(|e| e.to_string())?;
            let mut candidates = Vec::new();
            let mut seen = HashSet::new();
            let store =
                Store::open_read_workspace(&path, &workspace).map_err(|error| error.to_string())?;
            for (url, title, folder) in entries {
                let Ok(url) = panda_store::normalize_http_url(&url) else {
                    continue;
                };
                if seen.insert(url.clone())
                    && !store
                        .has_feed_url(&url)
                        .map_err(|error| error.to_string())?
                {
                    candidates.push((url, title, folder));
                }
            }
            drop(store);
            runtime.block_on(async {
                let mut fetched = stream::iter(candidates)
                    .map(|(url, title, folder)| async move {
                        let result = super::feed_fetch::fetch_feed_data(&url, None, None).await;
                        (url, title, folder, result)
                    })
                    .buffer_unordered(8);
                let mut added = 0;
                let mut failed = 0;
                let mut first_error = None;
                while let Some((url, title, folder, result)) = fetched.next().await {
                    let result = result
                        .map_err(|error| error.to_string())
                        .and_then(|fetched| {
                            if fetched.is_not_modified() {
                                return Err("Feed has no content yet".into());
                            }
                            let prepared = Store::prepare_fetched_feed(&url, fetched)
                                .map_err(|error| error.to_string())?;
                            let url = url.clone();
                            database.write(workspace.clone(), move |store| {
                                store.persist_imported_feed_response(&url, prepared, title, folder)
                            })
                        });
                    match result {
                        Ok(true) => added += 1,
                        Ok(false) => {}
                        Err(error) => {
                            failed += 1;
                            first_error.get_or_insert_with(|| format!("{url}: {error}"));
                        }
                    }
                }
                match first_error {
                    Some(error) => Err(format!(
                        "OPML import incomplete ({added} imported, {failed} failed): {error}"
                    )),
                    None => Ok(added),
                }
            })
        }
    });
}

fn read_opml(path: &Path) -> anyhow::Result<String> {
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= MAX_BYTES, "OPML file exceeds 8 MiB");
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(crate) fn write_opml_file(path: &Path, content: &str) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // Write beside the destination so the final rename stays on one volume.
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(content.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_opml_and_rejects_oversized_files() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let document = "<opml><head><title>订阅</title></head><body/></opml>";
        std::fs::write(file.path(), document).unwrap();
        assert_eq!(read_opml(file.path()).unwrap(), document);
        file.as_file().set_len(8 * 1024 * 1024 + 1).unwrap();
        assert!(
            read_opml(file.path())
                .unwrap_err()
                .to_string()
                .contains("exceeds 8 MiB")
        );
    }

    #[test]
    fn opml_export_replaces_an_existing_file_and_cleans_up_on_failure() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("subscriptions.opml");
        std::fs::write(&destination, "previous export").unwrap();
        write_opml_file(&destination, "<opml>订阅</opml>").unwrap();
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "<opml>订阅</opml>"
        );

        let blocked = directory.path().join("blocked.opml");
        std::fs::create_dir(&blocked).unwrap();
        let original = blocked.join("keep");
        std::fs::write(&original, "untouched").unwrap();
        assert!(write_opml_file(&blocked, "new contents").is_err());
        assert_eq!(std::fs::read_to_string(original).unwrap(), "untouched");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }
}

pub(super) fn export_opml(
    workspace: String,
    reply: oneshot::Sender<Result<String, String>>,
    state: &WorkerState,
) {
    let path = state.path.clone();
    let provider = state.provider_kind_for(&workspace);
    let config = provider.and_then(|kind| state.provider_settings(kind));
    long_job(reply, move |runtime| {
        if let (Some(kind), Some(config)) = (provider, config) {
            let remote = ProviderClient::new(kind, &config).map_err(|e| e.to_string())?;
            runtime
                .block_on(remote.export_opml())
                .map_err(|e| e.to_string())
        } else if provider.is_some() {
            Err("Connect the selected provider before exporting subscriptions".into())
        } else {
            Store::open_read_workspace(&path, &workspace)
                .map_err(|e| e.to_string())?
                .export_opml()
                .map_err(|e| e.to_string())
        }
    });
}
