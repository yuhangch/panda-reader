use super::articles::cache::RenderCache;
use super::database::DbWriter;
use super::diagnostics::{LogDetail, write_sync_log};
use super::worker::{WorkerState, background_job, remote_mark_lock};
use panda_providers::{ProviderClient, ProviderKind, SyncMode};
use panda_store::{PendingRemoteMark, Store};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;
use tokio::sync::oneshot;

#[derive(Clone, Debug, Default)]
pub(super) struct SyncOutcome {
    pub(super) saved: usize,
    changed_article_ids: Vec<i64>,
    mark_error: Option<String>,
}

impl SyncOutcome {
    fn refresh_result(self) -> Result<usize, String> {
        match self.mark_error {
            Some(error) => Err(error),
            None => Ok(self.saved),
        }
    }

    fn merge(&mut self, other: SyncOutcome) {
        self.saved += other.saved;
        self.changed_article_ids.extend(other.changed_article_ids);
    }
}

fn sync_log(
    database_path: &Path,
    detailed_logging: &AtomicBool,
    detail: LogDetail,
    level: &str,
    message: impl AsRef<str>,
) {
    write_sync_log(database_path, detailed_logging, detail, level, message);
}

// The caller holds the workspace lock while using remote IDs from the cache.
pub(super) async fn verify_cached_provider_account(
    path: &Path,
    workspace: &str,
    remote: &ProviderClient,
    kind: ProviderKind,
) -> Result<(), String> {
    let identity = remote.identity().await.map_err(|error| error.to_string())?;
    let cached = Store::open_read_workspace(path, workspace)
        .and_then(|store| store.provider_sync_state())
        .map_err(|error| error.to_string())?;
    if cached.is_some_and(|cached| {
        cached.account == identity.account
            && (cached.provider.is_empty() || cached.provider == kind.key())
    }) {
        Ok(())
    } else {
        Err("Sync the connected provider account before changing cached subscriptions or article state".into())
    }
}

pub(super) fn refresh_feed(
    workspace: String,
    id: i64,
    reply: oneshot::Sender<Result<usize, String>>,
    state: &WorkerState,
) {
    let path = state.path.clone();
    let provider = state.provider_kind_for(&workspace);
    let config = provider.and_then(|kind| state.provider_settings(kind));
    let database = state.database.clone();
    let detailed_logging = state.detailed_sync_logging.clone();
    background_job(reply, move |runtime| {
        let started = Instant::now();
        let result = (|| {
            if let (Some(kind), Some(config)) = (provider, config) {
                let remote = match ProviderClient::new(kind, &config) {
                    Ok(remote) => remote,
                    Err(error) => {
                        let message = format!("{} provider setup failed: {error:#}", kind.key());
                        sync_log(
                            &path,
                            &detailed_logging,
                            LogDetail::Summary,
                            "ERROR",
                            &message,
                        );
                        return Err(message);
                    }
                };
                let started = Instant::now();
                let refresh = runtime.block_on(async {
                    let lock = remote_mark_lock(&workspace);
                    let _guard = lock.lock().await;
                    verify_cached_provider_account(&path, &workspace, &remote, kind).await?;
                    let input = Store::open_read_workspace(&path, &workspace)
                        .and_then(|store| store.remote_feed_id(id))
                        .map_err(|error| error.to_string())?
                        .ok_or_else(|| "Provider feed has no remote ID".to_owned())?;
                    remote
                        .refresh_feed(input)
                        .await
                        .map_err(|error| error.to_string())
                });
                if let Err(error) = refresh {
                    let message = format!("{} single-feed refresh failed: {error:#}", kind.key());
                    sync_log(
                        &path,
                        &detailed_logging,
                        LogDetail::Summary,
                        "ERROR",
                        &message,
                    );
                    return Err(message);
                }
                sync_log(
                    &path,
                    &detailed_logging,
                    LogDetail::Summary,
                    "INFO",
                    format!(
                        "provider={} single-feed refresh accepted elapsed_ms={}",
                        kind.key(),
                        started.elapsed().as_millis()
                    ),
                );
                sync_provider(
                    &path,
                    &workspace,
                    &database,
                    &remote,
                    kind,
                    &detailed_logging,
                    runtime,
                )
                .and_then(SyncOutcome::refresh_result)
            } else if provider.is_some() {
                Err("Connect the selected provider before syncing".into())
            } else {
                let input = Store::open_read_workspace(&path, &workspace)
                    .and_then(|store| store.local_feed_refresh_input(id))
                    .map_err(|e| e.to_string())?;
                match runtime.block_on(super::feed_fetch::fetch_feed_data(
                    &input.url,
                    input.etag.as_deref(),
                    input.modified.as_deref(),
                )) {
                    Ok(fetched) => {
                        let revisions = Store::open_read_workspace(&path, &workspace)
                            .and_then(|store| store.article_source_revisions(input.id))
                            .map_err(|error| error.to_string())?;
                        let prepared = Store::prepare_fetched_feed_with_revisions(
                            &input.url, fetched, &revisions,
                        )
                        .map_err(|error| error.to_string())?;
                        database.write(workspace, move |store| {
                            let update = store.persist_prepared_feed(
                                &input.url,
                                Some(input.id),
                                prepared,
                            )?;
                            Ok(usize::from(update.feed_changed))
                        })
                    }
                    Err(error) => {
                        let message = error.to_string();
                        let failure = message.clone();
                        database.enqueue(workspace, move |store| {
                            store.set_feed_refresh_error(id, &input.url, &failure)
                        })?;
                        Err(message)
                    }
                }
            }
        })();
        match &result {
            Ok(count) => sync_log(
                &path,
                &detailed_logging,
                LogDetail::Summary,
                "INFO",
                format!(
                    "single-feed refresh completed feed_id={id} saved={count} elapsed_ms={}",
                    started.elapsed().as_millis()
                ),
            ),
            Err(error) => sync_log(
                &path,
                &detailed_logging,
                LogDetail::Summary,
                "ERROR",
                format!(
                    "single-feed refresh failed feed_id={id} elapsed_ms={} error={error}",
                    started.elapsed().as_millis()
                ),
            ),
        }
        result
    });
}

pub(super) fn refresh(
    workspace: String,
    force: bool,
    reply: oneshot::Sender<Result<usize, String>>,
    state: &WorkerState,
) {
    let path = state.path.clone();
    let provider = state.provider_kind_for(&workspace);
    let config = provider.and_then(|kind| state.provider_settings(kind));
    let cache = state.body_cache.clone();
    let database = state.database.clone();
    let detailed_logging = state.detailed_sync_logging.clone();
    background_job(reply, move |runtime| {
        let started = Instant::now();
        sync_log(
            &path,
            &detailed_logging,
            LogDetail::Summary,
            "INFO",
            format!(
                "sync started workspace={workspace} provider={} force={force}",
                provider.map_or("local", ProviderKind::key),
            ),
        );
        let result = if let (Some(kind), Some(config)) = (provider, config) {
            let remote = match ProviderClient::new(kind, &config) {
                Ok(remote) => remote,
                Err(error) => {
                    let message = format!("{} provider setup failed: {error:#}", kind.key());
                    sync_log(
                        &path,
                        &detailed_logging,
                        LogDetail::Summary,
                        "ERROR",
                        &message,
                    );
                    return Err(message);
                }
            };
            if force {
                let refresh_started = Instant::now();
                if let Err(error) = runtime.block_on(remote.refresh_all()) {
                    let message = format!("{} refresh-all request failed: {error:#}", kind.key());
                    sync_log(
                        &path,
                        &detailed_logging,
                        LogDetail::Summary,
                        "ERROR",
                        &message,
                    );
                    return Err(message);
                }
                sync_log(
                    &path,
                    &detailed_logging,
                    LogDetail::Detailed,
                    "INFO",
                    format!(
                        "provider={} forced refresh-all accepted elapsed_ms={}",
                        kind.key(),
                        refresh_started.elapsed().as_millis()
                    ),
                );
            } else {
                sync_log(
                    &path,
                    &detailed_logging,
                    LogDetail::Detailed,
                    "INFO",
                    format!(
                        "provider={} using current server state; refresh-all skipped",
                        kind.key()
                    ),
                );
            }
            sync_provider(
                &path,
                &workspace,
                &database,
                &remote,
                kind,
                &detailed_logging,
                runtime,
            )
        } else if provider.is_some() {
            Err("Connect the selected provider before syncing".into())
        } else {
            refresh_local_feeds(&path, &workspace, &database, runtime, force)
        };
        if let Ok(outcome) = &result {
            let mut cache = RenderCache::lock(&cache);
            for article_id in &outcome.changed_article_ids {
                cache.invalidate_article(*article_id);
            }
        }
        match &result {
            Ok(outcome) => sync_log(
                &path,
                &detailed_logging,
                LogDetail::Summary,
                "INFO",
                format!(
                    "sync completed saved={} changed_articles={} elapsed_ms={}",
                    outcome.saved,
                    outcome.changed_article_ids.len(),
                    started.elapsed().as_millis()
                ),
            ),
            Err(error) => sync_log(
                &path,
                &detailed_logging,
                LogDetail::Summary,
                "ERROR",
                format!(
                    "sync failed elapsed_ms={} error={error}",
                    started.elapsed().as_millis()
                ),
            ),
        }
        result.and_then(SyncOutcome::refresh_result)
    });
}

fn refresh_local_feeds(
    path: &Path,
    workspace: &str,
    database: &DbWriter,
    runtime: &tokio::runtime::Runtime,
    force: bool,
) -> Result<SyncOutcome, String> {
    let feeds = Store::open_read_workspace(path, workspace)
        .and_then(|store| store.local_feeds_to_refresh())
        .map_err(|error| error.to_string())?;
    let (outcome, successful, failures) = runtime.block_on(async {
        let semaphore = Arc::new(tokio::sync::Semaphore::new(8));
        let mut tasks = tokio::task::JoinSet::new();
        for feed in feeds {
            let semaphore = semaphore.clone();
            tasks.spawn(async move {
                let permit = semaphore
                    .acquire_owned()
                    .await
                    .map_err(|error| error.to_string())?;
                let result = super::feed_fetch::fetch_feed_data(
                    &feed.url,
                    if force { None } else { feed.etag.as_deref() },
                    if force {
                        None
                    } else {
                        feed.modified.as_deref()
                    },
                )
                .await;
                drop(permit);
                Ok::<_, String>((feed, result))
            });
        }
        let mut outcome = SyncOutcome::default();
        let mut successful = 0;
        let mut failures = Vec::new();
        while let Some(result) = tasks.join_next().await {
            let (feed, result) =
                result.map_err(|error| format!("Feed refresh task failed: {error}"))??;
            match result {
                Ok(fetched) => {
                    let revisions = Store::open_read_workspace(path, workspace)
                        .and_then(|store| store.article_source_revisions(feed.id))
                        .map_err(|error| error.to_string());
                    let prepared = revisions.and_then(|revisions| {
                        Store::prepare_fetched_feed_with_revisions(&feed.url, fetched, &revisions)
                            .map_err(|error| error.to_string())
                    });
                    match prepared {
                        Ok(prepared) => {
                            let url = feed.url.clone();
                            let display_url = url.clone();
                            let id = feed.id;
                            match database.write(workspace.to_owned(), move |store| {
                                store.persist_prepared_feed(&url, Some(id), prepared)
                            }) {
                                Ok(update) => {
                                    successful += 1;
                                    if update.feed_changed {
                                        outcome.saved += 1;
                                    }
                                    outcome
                                        .changed_article_ids
                                        .extend(update.changed_article_ids);
                                }
                                Err(error) => failures.push(format!("{display_url}: {error}")),
                            }
                        }
                        Err(error) => failures.push(format!("{}: {error}", feed.url)),
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    let failure = message.clone();
                    let url = feed.url.clone();
                    database
                        .enqueue(workspace.to_owned(), move |store| {
                            store.set_feed_refresh_error(feed.id, &url, &failure)
                        })
                        .map_err(|enqueue_error| format!("{message}; {enqueue_error}"))?;
                    failures.push(format!("{}: {message}", feed.url));
                }
            }
        }
        Ok::<_, String>((outcome, successful, failures))
    })?;
    if all_local_feeds_failed(successful, &failures) {
        return Err(format!(
            "All feeds failed to refresh: {}",
            failures.join("; ")
        ));
    }
    Ok(outcome)
}

fn all_local_feeds_failed(successful: usize, failures: &[String]) -> bool {
    successful == 0 && !failures.is_empty()
}

pub(super) fn sync_provider(
    path: &Path,
    workspace: &str,
    database: &DbWriter,
    remote: &ProviderClient,
    kind: ProviderKind,
    detailed_logging: &AtomicBool,
    runtime: &tokio::runtime::Runtime,
) -> Result<SyncOutcome, String> {
    runtime.block_on(sync_provider_async(
        path,
        workspace,
        database,
        remote,
        kind,
        detailed_logging,
    ))
}

async fn sync_provider_async(
    path: &Path,
    workspace: &str,
    database: &DbWriter,
    remote: &ProviderClient,
    kind: ProviderKind,
    detailed_logging: &AtomicBool,
) -> Result<SyncOutcome, String> {
    // Account detection, staging writes, pagination, and promotion must form one
    // serialized operation: every sync for this workspace shares one staging slot.
    let remote_lock = remote_mark_lock(workspace);
    let _guard = remote_lock.lock().await;

    let stage_started = Instant::now();
    let identity = match remote.identity().await {
        Ok(identity) => identity,
        Err(error) => {
            let message = format!("provider={} identity request failed: {error:#}", kind.key());
            sync_log(
                path,
                detailed_logging,
                LogDetail::Detailed,
                "ERROR",
                &message,
            );
            return Err(message);
        }
    };
    sync_log(
        path,
        detailed_logging,
        LogDetail::Detailed,
        "INFO",
        format!(
            "provider={} identity request completed elapsed_ms={}",
            kind.key(),
            stage_started.elapsed().as_millis()
        ),
    );
    let stage_started = Instant::now();
    let feeds = match remote.feeds().await {
        Ok(feeds) => feeds,
        Err(error) => {
            let message = format!("provider={} feeds request failed: {error:#}", kind.key());
            sync_log(
                path,
                detailed_logging,
                LogDetail::Detailed,
                "ERROR",
                &message,
            );
            return Err(message);
        }
    };
    sync_log(
        path,
        detailed_logging,
        LogDetail::Detailed,
        "INFO",
        format!(
            "provider={} feeds request completed feeds={} elapsed_ms={}",
            kind.key(),
            feeds.len(),
            stage_started.elapsed().as_millis()
        ),
    );
    let prior = Store::open_read_workspace(path, workspace)
        .and_then(|store| store.provider_sync_state())
        .map_err(|e| e.to_string())?;
    let account_changed = prior
        .as_ref()
        .is_some_and(|state| state.account != identity.account);
    let provider_changed = prior
        .as_ref()
        .is_some_and(|state| !state.provider.is_empty() && state.provider != kind.key());
    let reset = account_changed || provider_changed;
    let staging_workspace = format!("{workspace}:staging");
    let sync_workspace = if reset {
        staging_workspace.as_str()
    } else {
        workspace
    };
    let cursor = if reset {
        None
    } else {
        prior.as_ref().and_then(|state| state.cursor.clone())
    };
    let full_sync_at = if reset {
        None
    } else {
        prior
            .as_ref()
            .and_then(|state| state.last_full_sync_at.clone())
    };
    let last_full_sync = full_sync_at
        .as_deref()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&chrono::Utc));
    let mode = if reset || prior.is_none() || cursor.is_none() {
        SyncMode::Initial
    } else if !remote.capabilities().incremental_sync
        || last_full_sync
            .is_none_or(|last| chrono::Utc::now().signed_duration_since(last).num_days() >= 7)
    {
        SyncMode::Reconcile
    } else {
        SyncMode::Incremental
    };
    sync_log(
        path,
        detailed_logging,
        LogDetail::Detailed,
        "INFO",
        format!(
            "provider={} sync mode={mode:?} feeds={} reset={reset} elapsed_ms={}",
            kind.key(),
            feeds.len(),
            stage_started.elapsed().as_millis()
        ),
    );

    let account = identity.account;
    let cursor_for_write = cursor.clone();
    let full_sync_for_write = full_sync_at.clone();
    database
        .write(sync_workspace.to_owned(), move |store| {
            store.begin_provider_sync(
                kind,
                &account,
                cursor_for_write.as_ref(),
                full_sync_for_write.as_deref(),
                reset,
            )
        })
        .map_err(|e| e.to_string())?;

    let mut outcome = SyncOutcome::default();
    if !reset && let Err(error) = flush_remote_marks(path, workspace, database, remote).await {
        let message = format!("Could not sync reading state: {error}");
        sync_log(
            path,
            detailed_logging,
            LogDetail::Summary,
            "ERROR",
            &message,
        );
        // A rejected mark should not block new articles or remote deletions.
        // Incoming pages preserve local marks until they are acknowledged.
        outcome.mark_error = Some(message);
    }

    let feed_ids = database
        .write(sync_workspace.to_owned(), move |store| {
            store.save_remote_feeds(&feeds, kind)
        })
        .map_err(|e| e.to_string())?;
    let mut cursor = cursor;
    let mut seen_cursors: HashSet<_> = cursor.iter().map(|cursor| cursor.value.clone()).collect();
    let mut full_sync = matches!(mode, SyncMode::Initial | SyncMode::Reconcile);
    let mut page_number = 0usize;
    loop {
        page_number += 1;
        let page_started = Instant::now();
        let page = match remote.entries_page(mode, cursor.as_ref()).await {
            Ok(page) => page,
            Err(error) => {
                let message = format!(
                    "provider={} entries page {page_number} failed: {error:#}",
                    kind.key()
                );
                return Err(message);
            }
        };
        sync_log(
            path,
            detailed_logging,
            LogDetail::Detailed,
            "INFO",
            format!(
                "provider page={page_number} entries={} has_more={} fetch_ms={}",
                page.entries.len(),
                page.has_more,
                page_started.elapsed().as_millis()
            ),
        );
        full_sync |= page.full_sync;
        let next_cursor = page.next_cursor.clone();
        if page.has_more {
            let next = next_cursor.as_ref().ok_or_else(|| {
                "Provider returned another sync page without a continuation cursor".to_owned()
            })?;
            if !seen_cursors.insert(next.value.clone()) {
                return Err("Provider returned a repeated continuation cursor".into());
            }
        }
        let cursor_for_write = next_cursor.clone();
        let full_at = (!page.has_more && full_sync).then(|| chrono::Utc::now().to_rfc3339());
        let full_at_for_write = full_at.clone();
        let remote_ids: Vec<i64> = page.entries.iter().map(|entry| entry.id).collect();
        let known_revisions = Store::open_read_workspace(path, sync_workspace)
            .and_then(|store| store.remote_content_revisions_for_ids(&remote_ids))
            .map_err(|error| error.to_string())?;
        let entries =
            Store::prepare_remote_entries_with_revisions(page.entries, kind, &known_revisions)
                .map_err(|error| error.to_string())?;
        let prepared_count = entries.len();
        let ids = feed_ids.clone();
        let persist_started = Instant::now();
        let saved = database
            .write(sync_workspace.to_owned(), move |store| {
                let saved = store.save_prepared_remote_entries(&entries, &ids)?;
                store.update_provider_sync_cursor(
                    cursor_for_write.as_ref(),
                    full_at_for_write.as_deref(),
                )?;
                Ok(saved)
            })
            .map_err(|e| e.to_string())?;
        let saved_count = saved.count;
        let changed_count = saved.changed_article_ids.len();
        outcome.merge(SyncOutcome {
            saved: saved.count,
            changed_article_ids: saved.changed_article_ids,
            mark_error: None,
        });
        sync_log(
            path,
            detailed_logging,
            LogDetail::Detailed,
            "INFO",
            format!(
                "provider page={page_number} prepared={prepared_count} saved={saved_count} changed_articles={changed_count} persist_ms={}",
                persist_started.elapsed().as_millis()
            ),
        );
        if !page.has_more {
            break;
        }
        cursor = next_cursor;
    }
    if reset {
        let staging_workspace = staging_workspace.to_owned();
        database
            .write(workspace.to_owned(), move |store| {
                store.promote_provider_workspace(kind, &staging_workspace)
            })
            .map_err(|error| error.to_string())?;
    }
    Ok(outcome)
}

pub(super) async fn flush_remote_marks(
    path: &Path,
    workspace: &str,
    database: &DbWriter,
    remote: &ProviderClient,
) -> Result<(), String> {
    let pending: Vec<PendingRemoteMark> = Store::open_read_workspace(path, workspace)
        .and_then(|store| store.pending_remote_marks())
        .map_err(|error| error.to_string())?;
    let mut failure = None;
    for (field, value) in [
        ("is_read", true),
        ("is_read", false),
        ("is_starred", true),
        ("is_starred", false),
    ] {
        let marks: Vec<_> = pending
            .iter()
            .filter(|mark| mark.field == field && mark.value == value)
            .cloned()
            .collect();
        // Miniflux bookmarks are individual requests. Acknowledge each success
        // so a later failure cannot cause already accepted changes to be replayed.
        let batch_size = if field == "is_starred" && matches!(remote, ProviderClient::Miniflux(_)) {
            1
        } else {
            100
        };
        for batch in marks.chunks(batch_size) {
            let ids: Vec<_> = batch.iter().map(|mark| mark.remote_id).collect();
            let result = if field == "is_read" {
                remote.mark_entries_status(&ids, value).await
            } else {
                remote.set_starred_entries(&ids, value).await
            };
            if let Err(error) = result {
                failure.get_or_insert_with(|| error.to_string());
                continue;
            }
            let batch = batch.to_vec();
            database.write(workspace.to_owned(), move |store| {
                store.acknowledge_remote_marks(&batch).map(|_| ())
            })?;
        }
    }
    failure.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_successful_feeds_are_not_reported_as_total_failure() {
        let failures = vec!["https://example.com/broken.xml: timeout".to_owned()];
        assert!(!all_local_feeds_failed(1, &failures));
    }

    #[test]
    fn reports_failure_when_every_attempt_failed() {
        let failures = vec!["https://example.com/broken.xml: timeout".to_owned()];
        assert!(all_local_feeds_failed(0, &failures));
        assert!(!all_local_feeds_failed(0, &[]));
    }

    #[test]
    fn rejected_mark_does_not_block_pull_or_requeue_successful_marks() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (route, status, body) in [
                ("GET /v1/me", "200 OK", r#"{"id":1,"username":"reader"}"#),
                (
                    "GET /v1/feeds",
                    "200 OK",
                    r#"[{"id":1,"title":"Feed","feed_url":"https://example.org/feed"}]"#,
                ),
                (
                    "PUT /v1/entries",
                    "400 Bad Request",
                    r#"{"error_message":"rejected mark"}"#,
                ),
                ("PUT /v1/entries", "204 No Content", ""),
                (
                    "GET /v1/entries",
                    "200 OK",
                    r#"{"total":1,"entries":[{"id":3,"feed_id":1,"title":"New article","status":"unread"}]}"#,
                ),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 2048];
                let count = stream.read(&mut request).unwrap();
                assert!(String::from_utf8_lossy(&request[..count]).starts_with(route));
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reader.sqlite3");
        let database = DbWriter::start(path.clone()).unwrap();
        let workspace = "provider:miniflux";
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "INSERT INTO pending_remote_marks(workspace,remote_id,field,value,revision)
             VALUES('provider:miniflux',1,'is_read',1,1),('provider:miniflux',2,'is_read',0,1);",
            )
            .unwrap();
        let remote = ProviderClient::new(
            ProviderKind::Miniflux,
            &panda_providers::ProviderSettings {
                endpoint,
                username: String::new(),
                secret: "mock-token".into(),
            },
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = sync_provider(
            &path,
            workspace,
            &database,
            &remote,
            ProviderKind::Miniflux,
            &AtomicBool::new(false),
            &runtime,
        )
        .unwrap();
        assert_eq!(outcome.saved, 1);
        assert!(
            outcome
                .refresh_result()
                .unwrap_err()
                .contains("Could not sync reading state")
        );
        let store = Store::open_read_workspace(&path, workspace).unwrap();
        let pending = store.pending_remote_marks().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].remote_id, 1);
        let snapshot = store
            .snapshot(panda_core::Scope::All, "", 20, None, false)
            .unwrap();
        assert_eq!(snapshot.articles[0].title, "New article");
        server.join().unwrap();
    }
}
