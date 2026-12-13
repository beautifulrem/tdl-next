use std::collections::{HashMap, HashSet};

use tdl_core::MediaDescriptor;
use tdl_protocol::PeerIdKind;

use super::sources::collect_message_sources;
use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::events::{EngineEvent, NoticeLevel};
use crate::serve_stream::{ServeAllowlist, ServeMediaEntry};
use crate::services::{media_display_name, retry_on_flood};
use crate::takeout::TakeoutLease;

/// Resolved HTTP serve session containing allowlisted entries and an optional active takeout lease.
#[derive(Debug)]
pub struct ServeSession {
    pub allowlist: ServeAllowlist,
    pub takeout_lease: Option<TakeoutLease>,
    owner: std::sync::Weak<crate::engine::EngineInner>,
    _locks: crate::transfer_lock::TransferLocks,
}

impl ServeSession {
    /// Only clones of the preparing engine share the protected account and
    /// the backend that issued any active Takeout lease.
    pub fn belongs_to(&self, engine: &EngineHandle) -> bool {
        self.owner.ptr_eq(&engine.weak_inner())
            && self
                .takeout_lease
                .as_ref()
                .is_none_or(|lease| lease.uses_backend(engine.backend()))
    }

    /// Pin the account for a server that already has a resolved allowlist.
    pub async fn from_allowlist(
        engine: &EngineHandle,
        allowlist: ServeAllowlist,
    ) -> Result<Self, EngineError> {
        Ok(Self {
            allowlist,
            takeout_lease: None,
            owner: engine.weak_inner(),
            _locks: engine
                .acquire_transfer_locks(&engine.config().app.namespace, &engine.cancel_token())
                .await?,
        })
    }
}

/// Resolves `dl` sources into a [`ServeSession`] (retaining any active [`TakeoutLease`]).
pub(crate) async fn prepare_serve_session(
    engine: &EngineHandle,
    sources: &[String],
    takeout: bool,
    cancel: &CancelToken,
) -> Result<ServeSession, EngineError> {
    if sources.is_empty() {
        return Err(EngineError::InvalidInput(
            "no urls or files provided for serve".to_string(),
        ));
    }

    let locks = engine
        .acquire_transfer_locks(&engine.config().app.namespace, cancel)
        .await?;
    let (dialog_specs, _) =
        collect_message_sources(engine, sources, false, true, "downloaded", cancel).await?;
    if dialog_specs.is_empty() {
        return Err(EngineError::InvalidInput(
            "you must specify at least one message for serve".to_string(),
        ));
    }

    let takeout_lease = engine.acquire_optional_takeout(takeout, cancel).await?;

    let entries_res = collect_serve_entries(engine, &dialog_specs, cancel).await;
    let entries = match entries_res {
        Ok(entries) => entries,
        Err(err) => {
            if let Some(lease) = takeout_lease {
                let _ = lease.finish(false).await;
            }
            return Err(err);
        }
    };

    Ok(ServeSession {
        allowlist: ServeAllowlist::new(entries),
        takeout_lease,
        owner: engine.weak_inner(),
        _locks: locks,
    })
}

async fn collect_serve_entries(
    engine: &EngineHandle,
    dialog_specs: &[super::sources::DialogSourceSpec],
    cancel: &CancelToken,
) -> Result<Vec<ServeMediaEntry>, EngineError> {
    let mut entries = Vec::new();
    let mut seen: HashSet<(PeerIdKind, i64, i32)> = HashSet::new();
    let mut route_kinds: HashMap<(i64, i32), PeerIdKind> = HashMap::new();
    let mut skipped_unknown_size = 0usize;

    for spec in dialog_specs {
        let ids: Vec<i32> = spec.items.iter().map(|(id, _)| *id).collect();
        for chunk in ids.chunks(100) {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            let msgs = retry_on_flood(engine, cancel, || {
                engine.backend().get_messages(&spec.peer, chunk)
            })
            .await?;
            for msg in msgs {
                if msg.media.is_none() || !seen.insert((spec.peer.kind, spec.peer.id, msg.id)) {
                    continue;
                }
                let Some(total_size) = msg.media.as_ref().and_then(|m| m.size) else {
                    skipped_unknown_size += 1;
                    engine.bus().emit(EngineEvent::LogNotice {
                        level: NoticeLevel::Warn,
                        task_id: None,
                        message: format!(
                            "skipping message {}/{} in serve because media byte size is unknown",
                            spec.peer.id, msg.id
                        ),
                    });
                    continue;
                };
                if let Some(&prev_kind) = route_kinds.get(&(spec.peer.id, msg.id))
                    && prev_kind != spec.peer.kind
                {
                    return Err(EngineError::InvalidInput(format!(
                        "serve route /{}/{} collides across different peer kinds",
                        spec.peer.id, msg.id
                    )));
                }
                route_kinds.insert((spec.peer.id, msg.id), spec.peer.kind);
                let file_name = media_display_name(&msg);
                let mime_type = msg
                    .media
                    .as_ref()
                    .and_then(|m| m.mime_type.clone())
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                let msg_id = msg.id;
                let media = MediaDescriptor::try_from(msg)?;
                entries.push(ServeMediaEntry {
                    dialog_id: spec.peer.id,
                    message_id: msg_id,
                    file_name,
                    mime_type,
                    total_size,
                    // An attachment can change without changing the message date.
                    // Only the ETag identifies this version of the media.
                    mtime: None,
                    media,
                });
            }
        }
    }

    if entries.is_empty() {
        let msg = if skipped_unknown_size > 0 {
            "no streamable media with known byte size found for serve"
        } else {
            "no downloadable media found for serve"
        };
        return Err(EngineError::InvalidInput(msg.to_string()));
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tdl_core::AppConfig;
    use tdl_protocol::{
        FileLocation, MediaSummary, MessageSummary, OriginRef, PeerRefData, ProtocolError,
        async_trait,
    };
    use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
    use tdl_testkit::{InMemBackend, InMemHooks};

    use super::*;
    use crate::EngineConfig;
    use crate::services::dl::sources::DialogSourceSpec;

    struct UnknownSizeCollisionHooks;

    #[async_trait]
    impl InMemHooks for UnknownSizeCollisionHooks {
        async fn on_get_messages(
            &self,
            peer: &PeerRefData,
            ids: &[i32],
        ) -> Option<Result<Vec<MessageSummary>, ProtocolError>> {
            let size = match peer.kind {
                PeerIdKind::User => None,
                PeerIdKind::Channel => Some(4096),
                PeerIdKind::Chat => None,
            };
            let out = ids
                .iter()
                .map(|&id| MessageSummary {
                    id,
                    peer: peer.clone(),
                    from_id: None,
                    reply_to_msg_id: None,
                    reply_to_top_id: None,
                    grouped_id: None,
                    date: 1_700_000_000,
                    text: String::new(),
                    media: Some(MediaSummary {
                        location: FileLocation::Document {
                            dc_id: 1,
                            id: 500 + i64::from(id),
                            access_hash: 1,
                            file_reference: vec![1],
                            thumb_size: None,
                        },
                        origin: OriginRef::Message {
                            peer: peer.clone(),
                            message_id: id,
                        },
                        file_name: Some("file.bin".to_string()),
                        mime_type: Some("application/octet-stream".to_string()),
                        size,
                        video_meta: None,
                        audio_meta: None,
                    }),
                    views: None,
                    forwards: None,
                    mentioned: false,
                    silent: false,
                    from_scheduled: false,
                    pinned: false,
                    noforwards: false,
                    entities: Vec::new(),
                })
                .collect();
            Some(Ok(out))
        }
    }

    #[tokio::test]
    async fn skipped_unknown_size_media_does_not_trigger_route_collision() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = StorageHandle::open(StorageOptions::in_data_dir(tmp.path()))
            .await
            .expect("open storage");
        let secrets = SecretStore::open(tmp.path(), SecretBackendMode::EncryptedFileOnly)
            .expect("open secrets");
        let backend = Arc::new(InMemBackend::with_hooks(
            1,
            Arc::new(UnknownSizeCollisionHooks),
        ));
        let cfg = EngineConfig {
            app: AppConfig {
                data_dir: tmp.path().to_path_buf(),
                ..AppConfig::default()
            },
            ..EngineConfig::default()
        };
        let engine = EngineHandle::open(
            cfg,
            storage,
            secrets,
            Arc::clone(&backend) as Arc<dyn tdl_protocol::MtprotoBackend>,
            backend as Arc<dyn tdl_protocol::MediaPool>,
        )
        .await
        .expect("engine");

        let specs = vec![
            DialogSourceSpec {
                peer: PeerRefData {
                    kind: PeerIdKind::User,
                    id: 777,
                    access_hash: Some(1),
                },
                items: vec![(10, false)],
            },
            DialogSourceSpec {
                peer: PeerRefData {
                    kind: PeerIdKind::Channel,
                    id: 777,
                    access_hash: Some(2),
                },
                items: vec![(10, false)],
            },
        ];

        let entries = collect_serve_entries(&engine, &specs, &engine.cancel_token())
            .await
            .expect("skipped unknown-size entry must not reserve route_kinds");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].dialog_id, 777);
        assert_eq!(entries[0].message_id, 10);
        assert_eq!(entries[0].total_size, 4096);

        engine.shutdown().await.expect("shutdown");
    }
}
