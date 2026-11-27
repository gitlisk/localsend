//! A terminal-free clipboard receiver. The only authority to replace the
//! clipboard is a paired certificate presented on the TLS connection.
//! No web mode or automatic pairing is available in this command.

use super::{AppEvent, Network, discovery, spawn_staged_discovery, start_network, stop_network};
use crate::storage::{PairedDevices, Repository};
use anyhow::Context;
use localsend::discovery::DiscoveryEvent;
use localsend::http::server::common::save::FileUploadTarget;
use localsend::http::server::v2::{PrepareUploadDecisionV2, ServerEventV2, SessionEndReasonV2};
use localsend::model::transfer::FileDto;
use std::collections::{BTreeMap, HashMap};
use std::fs::{DirBuilder, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

const MAX_BATCH_FILES: usize = 100;
const MAX_BATCH_BYTES: u64 = 512 * 1024 * 1024;
// A disconnected sender must not reserve the only upload slot forever.
const MAX_BATCH_DURATION: Duration = Duration::from_secs(30 * 60);
const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FileState {
    Waiting,
    Receiving,
    Succeeded,
    Failed,
}

struct BatchFile {
    /// The actual, reserved destination, never a peer-provided path.
    path: PathBuf,
    attempt: u32,
    state: FileState,
}

struct FileResult {
    session_id: String,
    file_id: String,
    attempt: u32,
    success: bool,
}

struct Batch {
    session_id: String,
    directory: PathBuf,
    files: BTreeMap<String, BatchFile>,
    pending_results: usize,
    ended: Option<SessionEndReasonV2>,
    started: Instant,
}

impl Batch {
    fn create(
        destination: &Path,
        session_id: String,
        files: &HashMap<String, FileDto>,
    ) -> anyhow::Result<Self> {
        // Canonicalizing a user-selected root gives clipboard file URIs
        // absolute paths. Sender names are confined to a fresh private child.
        let destination = destination.canonicalize()?;
        let directory = destination.join(format!("clipboard-{}", uuid::Uuid::new_v4()));
        DirBuilder::new().mode(0o700).create(&directory)?;
        let reserved = (|| -> anyhow::Result<BTreeMap<String, BatchFile>> {
            let mut reserved = BTreeMap::new();
            let sorted: BTreeMap<_, _> = files.iter().collect();
            for (id, file) in sorted {
                let path = crate::util::unique_path(&directory, &file.file_name);
                // Reserve every name before accepting: repeated names cannot
                // race one another, and existing files are never overwritten.
                OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&path)?;
                reserved.insert(
                    id.clone(),
                    BatchFile {
                        path,
                        attempt: 0,
                        state: FileState::Waiting,
                    },
                );
            }
            Ok(reserved)
        })();
        let files = match reserved {
            Ok(files) => files,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&directory);
                return Err(error);
            }
        };
        Ok(Self {
            session_id,
            directory,
            files,
            pending_results: 0,
            ended: None,
            started: Instant::now(),
        })
    }

    fn begin_file(&mut self, file_id: &str) -> Option<(PathBuf, u32)> {
        if self.ended.is_some() {
            return None;
        }
        let file = self.files.get_mut(file_id)?;
        if file.state == FileState::Succeeded {
            return None;
        }
        // Core permits retries after a checksum mismatch. Its next FileUpload
        // can reach this loop before our task forwards the preceding result.
        // Number attempts so a late failure cannot replace a newer success.
        file.attempt += 1;
        file.state = FileState::Receiving;
        self.pending_results += 1;
        Some((file.path.clone(), file.attempt))
    }

    fn record_result(&mut self, result: FileResult) {
        if result.session_id != self.session_id {
            return;
        }
        let Some(file) = self.files.get_mut(&result.file_id) else {
            return;
        };
        self.pending_results = self.pending_results.saturating_sub(1);
        if result.attempt == file.attempt {
            file.state = match result.success {
                true => FileState::Succeeded,
                false => FileState::Failed,
            };
        }
    }

    fn settled(&self) -> bool {
        self.ended.is_some() && self.pending_results == 0
    }

    fn ready_to_publish(&self) -> bool {
        self.ended == Some(SessionEndReasonV2::Finished)
            && self.pending_results == 0
            && !self.files.is_empty()
            && self
                .files
                .values()
                .all(|file| file.state == FileState::Succeeded)
    }

    fn paths(&self) -> Vec<PathBuf> {
        self.files.values().map(|file| file.path.clone()).collect()
    }

    fn discard(self) {
        if std::fs::remove_dir_all(&self.directory).is_err() {
            eprintln!("Could not remove an incomplete clipboard transfer directory");
        }
    }
}

fn trusted_sender(sender_fingerprint: Option<&str>, paired: &PairedDevices) -> bool {
    // start_network is HTTPS-only with mandatory client certificates and no
    // browser mode. This is the certificate fingerprint, never info.fingerprint.
    sender_fingerprint.is_some_and(|fingerprint| paired.contains(fingerprint))
}

fn valid_files(files: &HashMap<String, FileDto>) -> bool {
    if files.is_empty() || files.len() > MAX_BATCH_FILES {
        return false;
    }
    let mut total = 0u64;
    for file in files.values() {
        // This service receives files, not the protocol's inline messages.
        // Never acknowledge a message whose content has not been published.
        if file.file_type == "text"
            || (file.file_type.starts_with("text/") && file.preview.is_some())
        {
            return false;
        }
        let Some(next) = total.checked_add(file.size) else {
            return false;
        };
        if next > MAX_BATCH_BYTES {
            return false;
        }
        total = next;
    }
    true
}

pub(super) async fn run(storage: Repository) -> anyhow::Result<()> {
    anyhow::ensure!(
        storage.paired.iter().next().is_some(),
        "No device is paired. Run interactive mode with the same configuration, verify your phone, and press P once before starting serve"
    );
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::time::timeout(
        CLIPBOARD_TIMEOUT,
        tokio::task::spawn_blocking(crate::clipboard::check_available),
    )
    .await
    .context("Clipboard availability check timed out; stopping the service")?
    .context("Clipboard availability check stopped")??;
    std::fs::create_dir_all(&storage.destination)
        .context("Could not create the clipboard receive directory")?;

    let identity = storage.identity.clone();
    let (events_tx, mut events_rx) = mpsc::channel::<AppEvent>(64);
    let Network {
        server,
        server_stop_tx,
        server_tx: _,
        mut server_rx,
        discovery,
        mut discovery_rx,
        discovery_stop_tx,
    } = start_network(&identity).await?;
    spawn_staged_discovery(
        discovery.clone(),
        events_tx,
        storage.paired.known_http_channels(),
        identity.port,
    );

    eprintln!(
        "Clipboard receiver ready on TCP {} (HTTPS, paired devices only)",
        server.port()
    );
    let mut batch: Option<Batch> = None;
    let mut results = JoinSet::<FileResult>::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let outcome = loop {
        tokio::select! {
            biased;
            _ = terminate.recv() => break Ok(()),
            _ = interrupt.recv() => break Ok(()),
            result = results.join_next(), if !results.is_empty() => {
                match result {
                    Some(Ok(result)) => {
                        if let Some(batch) = batch.as_mut() {
                            batch.record_result(result);
                        }
                    }
                    Some(Err(_)) => break Err(anyhow::anyhow!("A receive task stopped unexpectedly")),
                    None => {}
                }
            }
            event = server_rx.recv() => {
                let Some(event) = event else {
                    break Err(anyhow::anyhow!("The receive server stopped unexpectedly"));
                };
                match event {
                    ServerEventV2::PrepareUpload {
                        session_id, sender_fingerprint, files, decision_tx, ..
                    } => {
                        // Keep this authorization gate first: no preview,
                        // sender-provided content, or file path is handled
                        // before the TLS identity has matched the allowlist.
                        if !trusted_sender(sender_fingerprint.as_deref(), &storage.paired)
                            || batch.is_some()
                            || !valid_files(&files)
                        {
                            let _ = decision_tx.send(PrepareUploadDecisionV2::Decline);
                            continue;
                        }
                        if decision_tx.is_closed() {
                            continue;
                        }
                        match Batch::create(&storage.destination, session_id, &files) {
                            Ok(incoming) => {
                                let accepted = incoming.files.keys().cloned().collect();
                                if decision_tx.send(PrepareUploadDecisionV2::Accept(accepted)).is_ok() {
                                    eprintln!("Receiving {} file(s) from a paired device", incoming.files.len());
                                    batch = Some(incoming);
                                } else {
                                    incoming.discard();
                                }
                            }
                            Err(_) => {
                                // A local error may contain the remote filename;
                                // omit it from unattended service logs.
                                eprintln!("Could not reserve safe destinations; transfer declined");
                                let _ = decision_tx.send(PrepareUploadDecisionV2::Decline);
                            }
                        }
                    }
                    ServerEventV2::FileUpload { session_id, file_id, target_tx, .. } => {
                        let Some(active) = batch.as_mut().filter(|batch| batch.session_id == session_id) else {
                            continue;
                        };
                        let Some((path, attempt)) = active.begin_file(&file_id) else {
                            active.ended = Some(SessionEndReasonV2::Cancelled);
                            server.cancel_v2_session(&session_id).await;
                            continue;
                        };
                        let (result_tx, result_rx) = oneshot::channel();
                        results.spawn(async move {
                            FileResult {
                                session_id,
                                file_id,
                                attempt,
                                // Path results cover both exact length and the
                                // SHA-256 checksum verified by the core.
                                success: matches!(result_rx.await, Ok(Ok(()))),
                            }
                        });
                        let _ = target_tx.send(FileUploadTarget::Path {
                            path,
                            result_tx,
                            progress_tx: None,
                        });
                    }
                    ServerEventV2::SessionEnd { session_id, reason } => {
                        if let Some(active) = batch.as_mut().filter(|batch| batch.session_id == session_id) {
                            // Once cancelled, a late Finished can never authorize
                            // clipboard publication.
                            if active.ended != Some(SessionEndReasonV2::Cancelled) {
                                active.ended = Some(reason);
                            }
                        }
                    }
                    ServerEventV2::PrepareUploadAborted { session_id } => {
                        if let Some(active) = batch.as_mut().filter(|batch| batch.session_id == session_id) {
                            active.ended = Some(SessionEndReasonV2::Cancelled);
                        }
                    }
                    ServerEventV2::Register { ip, info } => {
                        if storage.paired.contains(&info.fingerprint) {
                            discovery::device_confirmed(&discovery, &identity.fingerprint, ip.to_string(), info);
                        }
                    }
                    ServerEventV2::ListenerFailed { .. } => {
                        break Err(anyhow::anyhow!("The receive listener failed"));
                    }
                    ServerEventV2::CancelReceived { .. } => {}
                }
            }
            Some(event) = discovery_rx.recv() => {
                if matches!(event, DiscoveryEvent::MulticastFailed) {
                    eprintln!("Multicast discovery stopped; direct-address reception remains available");
                }
            }
            Some(event) = events_rx.recv() => {
                if matches!(event, AppEvent::Log { .. }) {
                    eprintln!("Startup discovery could not reach every address");
                }
            }
            _ = tick.tick() => {
                if batch.as_ref().is_some_and(|batch| batch.started.elapsed() >= MAX_BATCH_DURATION) {
                    break Err(anyhow::anyhow!("The receive session exceeded its 30-minute limit"));
                }
            }
        }

        if batch.as_ref().is_some_and(Batch::settled) {
            let completed = batch.take().expect("settled batch exists");
            if !completed.ready_to_publish() {
                eprintln!("Transfer did not complete successfully; clipboard unchanged");
                completed.discard();
                continue;
            }
            let paths = completed.paths();
            let count = paths.len();
            // Serialize publication with acceptance of the next batch. An
            // earlier slow clipboard operation must not overwrite a newer one.
            let published = tokio::time::timeout(
                CLIPBOARD_TIMEOUT,
                tokio::task::spawn_blocking(move || crate::clipboard::publish_files(&paths)),
            )
            .await;
            match published {
                Ok(Ok(Ok(()))) => eprintln!("Copied {count} received file(s) to the clipboard"),
                Err(_) => {
                    eprintln!(
                        "Completed files retained in {}",
                        completed.directory.display()
                    );
                    // A blocking Wayland roundtrip cannot be cancelled. Exit
                    // the process, never accept a newer batch while this old
                    // worker could still take clipboard ownership later.
                    break Err(anyhow::anyhow!(
                        "Clipboard publication timed out; stopping the service"
                    ));
                }
                _ => eprintln!(
                    "Received {count} file(s), but clipboard publication failed; files retained in {}",
                    completed.directory.display()
                ),
            }
            // Keep complete batches on disk, including publication failures.
            // File-manager pastes may still refer to these exact paths later.
        }
    };

    if let Some(active) = &mut batch {
        active.ended = Some(SessionEndReasonV2::Cancelled);
        server.cancel_v2_session(&active.session_id).await;
    }
    stop_network(&server, Some(server_stop_tx), &discovery, discovery_stop_tx).await;
    // Stopping the server drops active connections and their result senders.
    // Drain receivers briefly before removing any incomplete staging files.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while results.join_next().await.is_some() {}
    })
    .await;
    if let Some(incomplete) = batch {
        incomplete.discard();
    }
    eprintln!("Clipboard receiver stopped");
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_directory() -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("localsend-serve-test-{}", uuid::Uuid::new_v4()));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        path
    }

    fn file(id: &str, name: &str, size: u64) -> FileDto {
        FileDto {
            id: id.to_string(),
            file_name: name.to_string(),
            size,
            file_type: "image/png".to_string(),
            sha256: None,
            preview: None,
            metadata: None,
        }
    }

    fn files() -> HashMap<String, FileDto> {
        HashMap::from([
            ("a".into(), file("a", "one.png", 20)),
            ("b".into(), file("b", "two.png", 30)),
        ])
    }

    fn result(batch: &Batch, file_id: &str, attempt: u32, success: bool) -> FileResult {
        FileResult {
            session_id: batch.session_id.clone(),
            file_id: file_id.into(),
            attempt,
            success,
        }
    }

    #[test]
    fn only_a_verified_paired_certificate_is_authorized() {
        let directory = temp_directory();
        let mut paired = PairedDevices::load(&directory).unwrap();
        paired
            .insert("VERIFIED".into(), "Phone".into(), vec![])
            .unwrap();
        assert!(trusted_sender(Some("VERIFIED"), &paired));
        assert!(!trusted_sender(Some("UNKNOWN"), &paired));
        assert!(!trusted_sender(None, &paired));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn enforces_file_count_total_size_and_inline_message_policy() {
        assert!(valid_files(&files()));
        assert!(!valid_files(&HashMap::new()));
        let many: HashMap<_, _> = (0..=MAX_BATCH_FILES)
            .map(|i| {
                let id = i.to_string();
                (id.clone(), file(&id, "a.png", 0))
            })
            .collect();
        assert!(!valid_files(&many));
        let mut oversized = files();
        oversized.get_mut("a").unwrap().size = MAX_BATCH_BYTES;
        assert!(!valid_files(&oversized));
        oversized.get_mut("a").unwrap().size = u64::MAX;
        assert!(!valid_files(&oversized));
        let mut message = files();
        message.get_mut("a").unwrap().file_type = "text/plain".into();
        message.get_mut("a").unwrap().preview = Some("remote content".into());
        assert!(!valid_files(&message));
    }

    #[test]
    fn reserves_safe_unique_private_paths_before_uploading() {
        let destination = temp_directory();
        let offered = HashMap::from([
            ("a".into(), file("a", "../../escape.png", 0)),
            ("b".into(), file("b", "C:\\folder\\escape.png", 0)),
        ]);
        let batch = Batch::create(&destination, "untrusted/../id".into(), &offered).unwrap();
        assert_eq!(batch.directory.parent(), Some(destination.as_path()));
        assert_eq!(
            std::fs::metadata(&batch.directory)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let paths = batch.paths();
        assert_ne!(paths[0], paths[1]);
        for path in &paths {
            assert_eq!(path.parent(), Some(batch.directory.as_path()));
            assert!(path.is_file());
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        batch.discard();
        std::fs::remove_dir_all(destination).unwrap();
    }

    #[test]
    fn requires_every_file_result_and_finished_in_either_order() {
        for finished_first in [false, true] {
            let destination = temp_directory();
            let mut batch = Batch::create(&destination, "session".into(), &files()).unwrap();
            batch.begin_file("a").unwrap();
            batch.begin_file("b").unwrap();
            if finished_first {
                batch.ended = Some(SessionEndReasonV2::Finished);
            }
            batch.record_result(result(&batch, "a", 1, true));
            assert!(!batch.ready_to_publish());
            batch.record_result(result(&batch, "b", 1, true));
            if !finished_first {
                assert!(!batch.ready_to_publish());
                batch.ended = Some(SessionEndReasonV2::Finished);
            }
            assert!(batch.ready_to_publish());
            batch.discard();
            std::fs::remove_dir_all(destination).unwrap();
        }
    }

    #[test]
    fn cancellation_failure_and_missing_files_never_publish() {
        for reason in [SessionEndReasonV2::Cancelled, SessionEndReasonV2::Finished] {
            let destination = temp_directory();
            let mut batch = Batch::create(&destination, "session".into(), &files()).unwrap();
            batch.begin_file("a").unwrap();
            batch.record_result(result(&batch, "a", 1, true));
            batch.ended = Some(reason);
            assert!(!batch.ready_to_publish());
            batch.files.get_mut("b").unwrap().state = FileState::Failed;
            assert!(!batch.ready_to_publish());
            if reason == SessionEndReasonV2::Cancelled {
                batch.files.get_mut("b").unwrap().state = FileState::Succeeded;
                assert!(!batch.ready_to_publish());
            }
            batch.discard();
            std::fs::remove_dir_all(destination).unwrap();
        }
    }

    #[test]
    fn a_late_failed_attempt_cannot_overwrite_a_successful_retry() {
        let destination = temp_directory();
        let mut batch = Batch::create(&destination, "session".into(), &files()).unwrap();
        batch.begin_file("a").unwrap();
        batch.begin_file("a").unwrap();
        batch.begin_file("b").unwrap();
        batch.record_result(result(&batch, "a", 2, true));
        batch.record_result(result(&batch, "b", 1, true));
        batch.ended = Some(SessionEndReasonV2::Finished);
        assert!(!batch.ready_to_publish());
        batch.record_result(result(&batch, "a", 1, false));
        assert!(batch.ready_to_publish());
        batch.discard();
        std::fs::remove_dir_all(destination).unwrap();
    }
}
