use crate::common::setup_engine;
use tdl_core::AppConfig;
use tdl_engine::{
    ChatExportOptions, ChatExportType, ChatUsersOptions, EngineError, ForwardMode, ForwardOptions,
    UploadOptions, format_chats_json, format_chats_jsonl, format_chats_table,
};
use tdl_protocol::{BackendConfig, ChatBackend, GrammersBackend, LinkTarget, PeerIdKind};
use tdl_testkit::{
    MockChannelSpec, MockChatSpec, MockForumTopicSpec, MockMessageExtras, MockMessageSpec,
    MockTelegramCluster, MockUserSpec,
};

#[track_caller]
fn read_export(path: impl AsRef<std::path::Path>) -> serde_json::Value {
    let data = std::fs::read(path).expect("exported file");
    serde_json::from_slice(&data).expect("valid JSON export")
}

#[tokio::test]
async fn canceling_on_the_last_export_page_preserves_existing_files() {
    use std::sync::Arc;
    use tdl_engine::{CancelToken, EngineConfig};
    use tdl_protocol::{
        HistoryQuery, MessageSummary, ParticipantFilter, PeerRefData, ProtocolError, UserSummary,
    };
    use tdl_testkit::{InMemBackend, InMemHooks};

    struct CancelOnLastPage(CancelToken, CancelToken);
    #[async_trait::async_trait]
    impl InMemHooks for CancelOnLastPage {
        async fn on_get_history(
            &self,
            _: &PeerRefData,
            _: &HistoryQuery,
        ) -> Option<Result<Vec<MessageSummary>, ProtocolError>> {
            self.0.cancel();
            Some(Ok(Vec::new()))
        }
        async fn on_list_participants(
            &self,
            _: &PeerRefData,
            filter: &ParticipantFilter,
        ) -> Option<Result<Vec<UserSummary>, ProtocolError>> {
            if matches!(filter, ParticipantFilter::Bots) {
                self.1.cancel();
            }
            Some(Ok(Vec::new()))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let state = dir.path().join("state");
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: state.clone(),
        ..Default::default()
    })
    .expect("config");
    let hooks = Arc::new(CancelOnLastPage(CancelToken::new(), CancelToken::new()));
    let backend = Arc::new(InMemBackend::with_hooks(1, hooks.clone()));
    let engine = crate::common::open_engine(&state, cfg, &backend).await;
    let out_dir = dir.path().join("exports");
    std::fs::create_dir(&out_dir).expect("mkdir");
    let output = out_dir.join("data.json");
    std::fs::write(&output, b"previous export").expect("seed");
    let chat = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("bench".into()),
                output: output.clone(),
                ..Default::default()
            },
            hooks.0.clone(),
        )
        .await;
    let users = engine
        .export_users(
            ChatUsersOptions {
                chat: "bench".into(),
                output: output.clone(),
                raw: false,
            },
            hooks.1.clone(),
        )
        .await;
    assert!(
        hooks.0.is_cancelled() && hooks.1.is_cancelled(),
        "chat={chat:?}, users={users:?}"
    );
    assert!(
        matches!(chat, Err(EngineError::Canceled)) && matches!(users, Err(EngineError::Canceled)),
        "chat={chat:?}, users={users:?}"
    );
    assert_eq!(std::fs::read(output).expect("read"), b"previous export");
    assert_eq!(std::fs::read_dir(out_dir).expect("exports").count(), 1);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn typed_export_previews_find_same_numbered_dialogs_in_memory() {
    use std::sync::Arc;
    use tdl_engine::{DownloadOptions, EngineConfig};
    use tdl_protocol::PeerRefData;
    use tdl_testkit::InMemBackend;

    let tmp = tempfile::tempdir().expect("tempdir");
    let mut backend = InMemBackend::new(1024);
    let mut sources = Vec::new();
    for (kind, file_id) in [
        (PeerIdKind::User, 101),
        (PeerIdKind::Chat, 102),
        (PeerIdKind::Channel, 103),
    ] {
        let peer = PeerRefData {
            id: 42,
            kind,
            access_hash: (kind != PeerIdKind::Chat).then_some(555),
        };
        let name = format!("{}.bin", kind.as_str());
        backend.seed_message(peer, 7, file_id, 1024, &name);
        let path = tmp.path().join(format!("{}.json", kind.as_str()));
        let export = serde_json::json!({
            "id": 42, "type": kind.as_str(),
            "messages": [{"type": "message", "id": 7, "file": name}]
        });
        std::fs::write(&path, export.to_string()).expect("export");
        sources.push(path.display().to_string());
    }
    let state = tmp.path().join("state");
    let cfg = EngineConfig::from_app_config(AppConfig {
        data_dir: state.clone(),
        ..Default::default()
    })
    .expect("config");
    let engine = crate::common::open_engine(&state, cfg, &Arc::new(backend)).await;
    let (plan, summary) = engine
        .preview_download(
            DownloadOptions {
                dir: tmp.path().join("out"),
                template: "{{ .FileName }}".into(),
                sources,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("preview");
    assert!(summary.failed.is_empty());
    let mut names: Vec<_> = plan
        .iter()
        .map(|item| item.destination.file_name().expect("file"))
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["channel.bin", "chat.bin", "user.bin"]);
    engine.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn basic_group_exports_creator_and_bot_buckets() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    cluster
        .seed_chat(MockChatSpec {
            id: 3101,
            title: "Basic group".into(),
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_user_with_flags(
            MockUserSpec {
                id: 4201,
                access_hash: 420_111,
                username: Some("helperbot".into()),
                first_name: Some("Helper".into()),
                last_name: None,
                phone: None,
                photo_id: None,
            },
            true,
            false,
        )
        .await;
    cluster.seed_chat_participants(3101, vec![1001, 4201]).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let users = |name: &str| ChatUsersOptions {
        chat: "-3101".into(),
        output: tmp.path().join(name),
        raw: false,
    };
    for raw in [false, true] {
        let opts = ChatUsersOptions {
            raw,
            ..users("group.json")
        };
        let summary = engine
            .export_users(opts, engine.cancel_token())
            .await
            .expect("export");
        assert_eq!(summary.users_count, 2);
        assert_eq!(summary.bots_count, 1);
        assert_eq!(summary.admins_count, 1);
        let json = read_export(summary.output_path);
        assert_eq!(json["admins"][0]["id"], 1001);
        let bot = &json["bots"][0];
        if raw {
            assert_eq!(bot["id"], 4201);
            assert_eq!(bot["access_hash"], 420_111);
            assert_eq!(bot["is_bot"], true);
            assert!(bot.get("phone").is_some_and(serde_json::Value::is_null));
        } else {
            assert_eq!(
                bot,
                &serde_json::json!({
                    "id": 4201, "username": "helperbot", "first_name": "Helper", "bot": true
                })
            );
        }
    }
    cluster.hide_chat_participants(3101).await;
    let hidden = engine
        .export_users(users("hidden.json"), engine.cancel_token())
        .await
        .expect("hidden");
    assert_eq!(hidden.skipped_buckets, ["users", "admins", "bots"]);

    cluster.seed_chat_participants(3101, vec![1001]).await;
    let visible = engine
        .export_users(users("visible.json"), engine.cancel_token())
        .await
        .expect("visible");
    assert_eq!(visible.users_count, 1);
    assert_eq!(visible.bots_count, 0);
    assert!(visible.skipped_buckets.is_empty());
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

async fn seed_overlapping_recipients(cluster: &MockTelegramCluster) {
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            7201,
            720_001,
            "Channel",
            Some("channel7201"),
        ))
        .await;
    cluster
        .seed_user(MockUserSpec {
            id: 7201,
            access_hash: 720_002,
            username: Some("person7201".into()),
            first_name: Some("Person".into()),
            last_name: None,
            phone: None,
            photo_id: None,
        })
        .await;
}

#[tokio::test]
async fn slowmode_does_not_delay_a_user_with_the_same_id_as_a_channel() {
    let cluster = MockTelegramCluster::start().await;
    seed_overlapping_recipients(&cluster).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let upload = |name: &str, recipient: &str| {
        let file = tmp.path().join(name);
        std::fs::write(&file, name).expect("payload");
        UploadOptions {
            paths: vec![file],
            chat: Some(recipient.into()),
            ..Default::default()
        }
    };
    cluster
        .faults
        .update(|f| f.next_slowmode_wait = Some(60))
        .await;
    let mut rx = engine.subscribe();
    let stop = engine.cancel_token();
    let mut channel =
        Box::pin(engine.submit_upload(upload("channel.bin", "-1000000007201"), stop.clone()));
    let channel_wait = async {
        loop {
            if matches!(
                rx.recv().await.expect("event"),
                tdl_engine::EngineEvent::RateLimitWait {
                    kind: tdl_engine::RateLimitKind::SlowmodeWait,
                    peer_id: Some(7201),
                    ..
                }
            ) {
                break;
            }
        }
    };
    tokio::select! {
        result = &mut channel => panic!("expected channel slowmode, got {result:?}"),
        result = tokio::time::timeout(std::time::Duration::from_secs(10), channel_wait) => {
            result.expect("missing slowmode event");
        }
    }
    let user = engine.submit_upload(upload("user.bin", "user:7201"), engine.cancel_token());
    let sent = tokio::time::timeout(std::time::Duration::from_secs(5), user)
        .await
        .expect("user blocked by channel slowmode")
        .expect("user upload");
    assert_eq!(sent.uploaded[0].target.kind, PeerIdKind::User);
    stop.cancel();
    let stopped = tokio::time::timeout(std::time::Duration::from_secs(5), channel)
        .await
        .expect("slowmode wait ignored cancellation");
    assert!(matches!(stopped, Err(EngineError::Canceled)));
    assert_eq!(cluster.sent_records().await.len(), 1);
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn ambiguous_positive_ids_never_pick_a_recipient_by_probe_order() {
    let cluster = MockTelegramCluster::start().await;
    seed_overlapping_recipients(&cluster).await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let path = tmp.path().join("sample.bin");
    std::fs::write(&path, b"test file").expect("source");
    let upload = |target: &str| UploadOptions {
        paths: vec![path.clone()],
        chat: Some(target.into()),
        ..Default::default()
    };
    for cached in [false, true] {
        if cached {
            let rows = engine
                .list_chats(None, None, &engine.cancel_token())
                .await
                .expect("dialogs");
            assert_eq!(rows.iter().filter(|row| row.id == 7201).count(), 2);
        }
        let res = engine
            .submit_upload(upload("7201"), engine.cancel_token())
            .await;
        assert!(matches!(res, Err(EngineError::InvalidInput(_))), "{res:?}");
        assert!(cluster.sent_records().await.is_empty());
    }
    for (target, kind) in [("user:7201", "user"), ("-1000000007201", "channel")] {
        engine
            .submit_upload(upload(target), engine.cancel_token())
            .await
            .expect("typed recipient");
        let records = cluster.sent_records().await;
        let sent = records.last().expect("receipt");
        assert_eq!(sent.to_peer_kind.as_deref(), Some(kind));
        assert_eq!(sent.to_peer_id, Some(7201));
    }
    assert_eq!(cluster.sent_records().await.len(), 2);
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn chat_list_identifies_same_numbered_basic_groups_and_supergroups() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_chat(MockChatSpec {
            id: 7301,
            title: "Basic".into(),
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec::megagroup(7301, 73001, "Super", None))
        .await;
    cluster
        .seed_message(MockMessageSpec::new(7301, 11, "source"))
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let source = tmp.path().join("sample.bin");
    std::fs::write(&source, b"source").expect("upload input");
    let dialogs = engine
        .list_chats(None, None, &engine.cancel_token())
        .await
        .expect("dialogs");
    let table = format_chats_table(&dialogs);
    let json = serde_json::to_value(&dialogs).expect("json");
    for (title, target, expected) in [
        ("Basic", "-7301", "chat"),
        ("Super", "-1000000007301", "channel"),
    ] {
        let row = json
            .as_array()
            .expect("array")
            .iter()
            .find(|row| row["visible_name"] == title)
            .expect("group");
        assert_eq!(row["id"], 7301);
        assert_eq!(row["type"], "group");
        assert_eq!(row["target"], target);
        let input = row["target"].as_str().expect("copyable target");
        let (items, _) = engine
            .preview_upload(
                UploadOptions {
                    paths: vec![source.clone()],
                    chat: Some(input.into()),
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect("upload preview");
        assert_eq!(items[0].target_peer_kind, expected);
        let plan = engine
            .submit_forward(
                ForwardOptions {
                    from: vec!["https://t.me/c/7301/11".into()],
                    to: Some(input.into()),
                    dry_run: true,
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect("forward preview");
        assert_eq!(plan.dry_run_items[0].to_peer_kind, expected);
        let line = table.lines().find(|s| s.contains(title)).expect("row");
        assert!(
            line.split_whitespace().any(|field| field == target),
            "{line}"
        );
    }
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn protocol_numeric_peer_resolution_bot_api_and_caching() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            2001,
            555_001,
            "Chan 2001",
            Some("chan2001"),
        ))
        .await;
    cluster
        .seed_chat(MockChatSpec {
            id: 3001,
            title: "Legacy 3001".into(),
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_user(MockUserSpec {
            id: 4001,
            access_hash: 777_001,
            username: Some("alice".into()),
            first_name: Some("Alice".into()),
            last_name: None,
            phone: None,
            photo_id: None,
        })
        .await;

    let backend =
        GrammersBackend::connect(cluster.build_client_session(), BackendConfig::default())
            .await
            .expect("connect backend");

    // Bot-API -1002001 -> Channel 2001
    let ch = backend
        .resolve_peer(&LinkTarget::NumericId(-1_000_000_002_001))
        .await
        .expect("bot api channel");
    assert_eq!(ch.kind, PeerIdKind::Channel);
    assert_eq!(ch.id, 2001);
    assert_eq!(ch.access_hash, Some(555_001));

    // Positive numeric channel ID
    let ch_pos = backend
        .resolve_peer(&LinkTarget::NumericId(2001))
        .await
        .expect("pos channel");
    assert_eq!(ch_pos, ch);

    // A valid, large user ID is outside the basic group and ordinary channel
    // ranges. It must never resolve to the cached channel with ID 2001.
    let large = 1_000_000_002_001;
    assert!(matches!(
        backend.resolve_peer(&LinkTarget::NumericId(large)).await,
        Err(tdl_protocol::ProtocolError::NotFound(_))
    ));
    cluster
        .seed_user(MockUserSpec {
            id: large,
            access_hash: 891,
            username: None,
            first_name: Some("Large ID".into()),
            last_name: None,
            phone: None,
            photo_id: None,
        })
        .await;
    let user = backend
        .resolve_peer(&LinkTarget::NumericId(large))
        .await
        .expect("large user ID");
    assert_eq!((user.kind, user.id), (PeerIdKind::User, large));

    // Negative legacy chat -3001 -> Chat 3001
    let chat = backend
        .resolve_peer(&LinkTarget::NumericId(-3001))
        .await
        .expect("neg chat");
    assert_eq!(chat.kind, PeerIdKind::Chat);
    assert_eq!(chat.id, 3001);

    // Positive numeric user ID
    let usr = backend
        .resolve_peer(&LinkTarget::NumericId(4001))
        .await
        .expect("pos user");
    assert_eq!(usr.kind, PeerIdKind::User);
    assert_eq!(usr.id, 4001);

    // Unknown ID and i64::MIN must return NotFound without panicking
    assert!(
        backend
            .resolve_peer(&LinkTarget::NumericId(9_999_999))
            .await
            .is_err()
    );
    assert!(
        backend
            .resolve_peer(&LinkTarget::NumericId(i64::MIN))
            .await
            .is_err()
    );

    backend.shutdown().await;
}

mod export;

#[tokio::test]
async fn unjoined_broadcast_threads_use_discussion_chat_but_group_backlinks_do_not() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            7501,
            750_111,
            "Unjoined Broadcast",
            Some("unjoined7501"),
        ))
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            forum: true,
            ..MockChannelSpec::megagroup(7502, 750_222, "Linked Discuss", Some("linked7502"))
        })
        .await;
    cluster.set_channel_linked_chat(7501, 7502).await;
    cluster.seed_blocked_peer(3, 7501).await; // omitted from list_dialogs()
    cluster
        .seed_unjoined_channel(MockChannelSpec {
            forum: true,
            ..MockChannelSpec::megagroup(
                7503,
                750_333,
                "Unjoined Megagroup",
                Some("unjoinedmg7503"),
            )
        })
        .await;
    cluster.set_channel_linked_chat(7503, 7501).await;
    for (channel, message, topic) in [(7502, 5, 77), (7503, 9, 88)] {
        cluster
            .seed_message_rich(
                MockMessageSpec::new(channel, message, "reply"),
                MockMessageExtras {
                    has_media: false,
                    reply_to_top_id: Some(topic),
                    ..Default::default()
                },
            )
            .await;
    }
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let mg_linked = backend
        .get_linked_chat(&tdl_protocol::PeerRefData {
            id: 7503,
            kind: PeerIdKind::Channel,
            access_hash: Some(750_333),
        })
        .await
        .expect("get_linked_chat");
    assert!(
        mg_linked.is_none(),
        "megagroup back-link must not be treated as discussion group"
    );
    for (target, thread, expected_chat) in [("7501", 77, 7502), ("unjoinedmg7503", 88, 7503)] {
        let output = tmp.path().join(format!("topic_{thread}.json"));
        let summary = engine
            .export_chat(
                ChatExportOptions {
                    chat: Some(target.into()),
                    export_type: ChatExportType::Last { count: 5 },
                    thread: Some(thread),
                    all: true,
                    output: output.clone(),
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect("export topic");
        assert_eq!(summary.chat_id, expected_chat);
        assert_eq!(summary.exported_count, 1);
        let json = read_export(output);
        assert_eq!(json["id"], expected_chat);
        assert_eq!(json["type"], "channel");
    }
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn allowed_chats_limit_dialogs_history_and_topics() {
    let cluster = MockTelegramCluster::start().await;
    for (id, hash, name) in [(7601, 760_111, "allowed7601"), (7602, 760_222, "other7602")] {
        cluster
            .seed_channel(MockChannelSpec::megagroup(id, hash, name, Some(name)))
            .await;
    }
    let app = AppConfig {
        allowed_chats: Some(vec!["-1000000007601".into()]),
        ..AppConfig::default()
    };
    let (tmp, engine, _backend) = setup_engine(&cluster, app).await;
    let cancel = engine.cancel_token();

    let dialogs = engine.list_dialogs(&cancel).await.expect("dialogs");
    let ids: Vec<_> = dialogs.iter().map(|d| d.peer.id).collect();
    assert_eq!(ids, [7601]);

    let other = tdl_protocol::PeerRefData {
        id: 7602,
        kind: PeerIdKind::Channel,
        access_hash: Some(760_222),
    };
    let history = engine
        .get_history(&other, tdl_protocol::HistoryQuery::default(), &cancel)
        .await;
    assert!(
        matches!(history, Err(EngineError::Policy(_))),
        "{history:?}"
    );
    let topics = engine.list_forum_topics(&other, &cancel).await;
    assert!(matches!(topics, Err(EngineError::Policy(_))), "{topics:?}");

    // A download that was stored before the limit was set is not resumed.
    let file = cluster.seed_file(7603, vec![7; 4096]).await;
    for origin in [
        tdl_protocol::OriginRef::Message {
            peer: other,
            message_id: 1,
        },
        tdl_protocol::OriginRef::Unknown,
    ] {
        let mut request = crate::common::download_request_for_file(
            Some(tdl_core::TransferId::new()),
            tmp.path().to_path_buf(),
            "stored.bin",
            4096,
            file.clone(),
            true,
            true,
        );
        request.media.origin = origin;
        let resumed = engine.resume_download(request, cancel.clone()).await;
        assert!(matches!(resumed, Err(EngineError::Policy(_))));
    }
    assert!(!tmp.path().join("stored.bin").exists());
}
