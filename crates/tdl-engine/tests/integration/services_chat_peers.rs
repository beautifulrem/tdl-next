use crate::common::setup_engine;
use tdl_core::AppConfig;
use tdl_engine::{
    ChatExportOptions, ChatExportType, ChatUsersOptions, EngineError, ForwardMode, ForwardOptions,
    UploadOptions, format_chats_json, format_chats_jsonl, format_chats_table,
};
use tdl_protocol::{BackendConfig, GrammersBackend, LinkTarget, MtprotoBackend, PeerIdKind};
use tdl_testkit::{
    MockChannelSpec, MockChatSpec, MockForumTopicSpec, MockMessageExtras, MockMessageSpec,
    MockTelegramCluster, MockUserSpec,
};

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
    let output = tmp.path().join("group.json");
    let summary = engine
        .export_users(
            ChatUsersOptions {
                chat: "-3101".into(),
                output: output.clone(),
                raw: false,
            },
            engine.cancel_token(),
        )
        .await
        .expect("export");
    assert_eq!(summary.users_count, 2);
    assert_eq!(summary.bots_count, 1);
    assert_eq!(summary.admins_count, 1);
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(output).expect("read")).expect("json");
    assert_eq!(json["bots"][0]["id"], 4201);
    assert_eq!(json["admins"][0]["id"], 1001);

    let users = |name: &str| ChatUsersOptions {
        chat: "-3101".into(),
        output: tmp.path().join(name),
        raw: false,
    };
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
        .seed_channel(MockChannelSpec {
            id: 7201,
            access_hash: 720_001,
            title: "Channel".into(),
            username: Some("channel7201".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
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
                .list_chats(&engine.cancel_token())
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
        .seed_channel(MockChannelSpec {
            id: 7301,
            access_hash: 73001,
            title: "Super".into(),
            username: None,
            broadcast: false,
            megagroup: true,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_message(MockMessageSpec {
            id: 11,
            peer_id: 7301,
            grouped_id: None,
            text: "source".into(),
            file_id: 0,
            file_name: String::new(),
            dc_id: 1,
        })
        .await;
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let source = tmp.path().join("sample.bin");
    std::fs::write(&source, b"source").expect("upload input");
    let dialogs = engine
        .list_chats(&engine.cancel_token())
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
        .seed_channel(MockChannelSpec {
            id: 2001,
            access_hash: 555_001,
            title: "Chan 2001".into(),
            username: Some("chan2001".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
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

#[tokio::test]
async fn chat_ls_export_short_batch_replies_and_users_admin_skip() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 5001,
            access_hash: 500_111,
            title: "Broadcast News".into(),
            username: Some("news5001".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 5002,
            access_hash: 500_222,
            title: "Forum Group".into(),
            username: Some("forum5002".into()),
            broadcast: false,
            megagroup: true,
            forum: true,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster.set_channel_linked_chat(5001, 5002).await;
    cluster
        .seed_forum_topics(
            5002,
            vec![MockForumTopicSpec {
                id: 77,
                title: "Topic 77".into(),
                top_message: 15,
                date: 1_700_000_050,
                closed: false,
                pinned: false,
                hidden: false,
            }],
        )
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 5003,
            access_hash: 500_333,
            title: "Blocked Channel".into(),
            username: None,
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster.seed_blocked_peer(3, 5003).await;
    cluster.seed_forbidden_channel(5004, "Forbidden").await;

    cluster
        .seed_user(MockUserSpec {
            id: 9001,
            access_hash: 91,
            username: Some("u1".into()),
            first_name: Some("User".into()),
            last_name: Some("One".into()),
            phone: Some("+1001".into()),
            photo_id: None,
        })
        .await;
    cluster
        .seed_user(MockUserSpec {
            id: 9002,
            access_hash: 92,
            username: Some("bot1".into()),
            first_name: Some("Bot".into()),
            last_name: None,
            phone: None,
            photo_id: None,
        })
        .await;
    cluster
        .seed_channel_participants(5002, "recent", vec![9001, 9002])
        .await;
    cluster
        .seed_channel_participants(5002, "bots", vec![9002])
        .await;

    // The post and its replies have independent message IDs in different peers.
    for (peer_id, i) in (1..=12i32)
        .map(|i| (5001, i))
        .chain((10..=12).map(|i| (5002, i)))
    {
        let has_media = i % 2 == 0;
        let reply_top = (peer_id == 5002).then_some(77);
        cluster
            .seed_message_rich(
                MockMessageSpec {
                    id: i,
                    peer_id,
                    grouped_id: None,
                    text: format!("msg {i}"),
                    file_id: 7000 + i64::from(i),
                    file_name: format!("file_{i}.bin"),
                    dc_id: 1,
                },
                MockMessageExtras {
                    date: Some(1_700_000_000 + i * 10),
                    has_media,
                    reply_to_top_id: reply_top,
                    ..Default::default()
                },
            )
            .await;
    }

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    // 1. chat ls: skips blocked (5003) and forbidden (5004), populates forum topics
    let all_chats = engine
        .list_chats(&engine.cancel_token())
        .await
        .expect("list chats");
    assert!(!all_chats.iter().any(|c| c.id == 5003 || c.id == 5004));
    assert!(
        all_chats
            .iter()
            .any(|c| c.id == 5001 && c.dialog_type == "channel")
    );
    let forum = all_chats.iter().find(|c| c.id == 5002).expect("forum");
    assert_eq!(forum.dialog_type, "group");
    assert_eq!(forum.topics.len(), 1);
    assert_eq!(forum.topics[0].title, "Topic 77");
    let tbl = format_chats_table(&all_chats);
    assert!(tbl.contains("Topic 77"));
    let wide = format_chats_table(&[tdl_engine::ChatDialogRecord {
        id: 1,
        target: "-1".into(),
        dialog_type: "group".into(),
        visible_name: "中文群组\n名称".into(),
        username: String::new(),
        topics: Vec::new(),
        topics_error: None,
    }]);
    let row = wide.lines().nth(1).expect("row");
    assert_eq!(
        tdl_core::text::display_width(row),
        12 + 1 + 8 + 1 + 20 + 1 + 20 + 1 + 20 + 1 + 1
    );
    assert!(row.contains("中文群组 名称"));
    assert!(format_chats_json(&all_chats).is_ok());
    assert!(format_chats_jsonl(&all_chats).is_ok());

    // 2. chat export: short-batch (<100), --all, --with-content, --raw, --topic (linked_chat_id)
    let export_all_path = tmp.path().join("export_all.json");
    let exp_all = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("5001".into()),
                export_type: ChatExportType::Id {
                    min_id: Some(3),
                    max_id: Some(10),
                },
                all: true,
                with_content: true,
                raw: true,
                output: export_all_path.clone(),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("export all");
    assert_eq!(exp_all.chat_id, 5001);
    assert_eq!(exp_all.exported_count, 8);
    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&export_all_path).expect("test"))
            .expect("test");
    assert_eq!(parsed["id"], 5001);
    assert_eq!(parsed["type"], "channel");
    assert_eq!(parsed["messages"].as_array().expect("test").len(), 8);
    assert!(parsed["messages"][0]["raw"].is_object());
    assert!(parsed["messages"][0]["text"].is_string());

    let export_topic_path = tmp.path().join("export_topic.json");
    let exp_topic = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("5001".into()),
                export_type: ChatExportType::Last { count: 2 },
                thread: Some(77),
                all: true,
                output: export_topic_path.clone(),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("export topic");
    assert_eq!(exp_topic.chat_id, 5002); // linked_chat_id!
    assert_eq!(exp_topic.exported_count, 2);
    let parsed_topic: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&export_topic_path).expect("test"))
            .expect("test");
    assert_eq!(parsed_topic["type"], "channel"); // linked megagroup exports as channel kind

    // 3. chat users: partial-skip on CHAT_ADMIN_REQUIRED for admins/kicked/banned
    cluster
        .faults
        .update(|f| {
            f.chat_admin_required_filters
                .extend(["admins", "kicked", "banned"].map(str::to_string));
        })
        .await;
    let users_out = tmp.path().join("users.json");
    let u_sum = engine
        .export_users(
            ChatUsersOptions {
                chat: "5002".into(),
                output: users_out.clone(),
                raw: false,
            },
            engine.cancel_token(),
        )
        .await
        .expect("export users partial skip");
    assert_eq!(u_sum.users_count, 2);
    assert_eq!(u_sum.bots_count, 1);
    assert_eq!(u_sum.skipped_buckets, vec!["admins", "kicked", "banned"]);
    let u_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&users_out).expect("test")).expect("test");
    assert_eq!(u_json["id"], 5002);
    assert_eq!(u_json["users"].as_array().expect("test").len(), 2);
    assert_eq!(u_json["admins"].as_array().expect("test").len(), 0);

    // Reject User peer in export_users
    let user_err = engine
        .export_users(
            ChatUsersOptions {
                chat: "9001".into(),
                output: tmp.path().join("bad_users.json"),
                raw: false,
            },
            engine.cancel_token(),
        )
        .await;
    assert!(matches!(user_err, Err(EngineError::InvalidInput(_))));

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn negative_topic_id_is_rejected_while_zero_preserves_omission_compat() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 7601,
            access_hash: 760_111,
            title: "Topic Validation Forum".into(),
            username: Some("topicval7601".into()),
            broadcast: false,
            megagroup: true,
            forum: true,
            noforwards: false,
            photo_id: None,
        })
        .await;
    cluster
        .seed_message_rich(
            MockMessageSpec {
                id: 10,
                peer_id: 7601,
                grouped_id: None,
                text: "forum root msg".into(),
                file_id: 0,
                file_name: String::new(),
                dc_id: 1,
            },
            MockMessageExtras {
                has_media: false,
                ..Default::default()
            },
        )
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let sample_file = tmp.path().join("topic_test.txt");
    std::fs::write(&sample_file, b"payload").expect("write");

    for bad_topic in [-1, -42, i32::MIN] {
        let up_err = engine
            .submit_upload(
                UploadOptions {
                    paths: vec![sample_file.clone()],
                    chat: Some("topicval7601".into()),
                    topic_id: Some(bad_topic),
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect_err("negative topic_id on upload must fail");
        assert!(
            matches!(up_err, EngineError::InvalidInput(_)),
            "expected InvalidInput for upload topic_id={bad_topic}, got {up_err:?}"
        );

        let fwd_err = engine
            .submit_forward(
                ForwardOptions {
                    from: vec!["https://t.me/topicval7601/10".into()],
                    to: Some("topicval7601".into()),
                    topic_id: Some(bad_topic),
                    dry_run: true,
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect_err("negative topic_id on forward must fail");
        assert!(
            matches!(fwd_err, EngineError::InvalidInput(_)),
            "expected InvalidInput for forward topic_id={bad_topic}, got {fwd_err:?}"
        );

        let exp_err = engine
            .export_chat(
                ChatExportOptions {
                    chat: Some("topicval7601".into()),
                    export_type: ChatExportType::Last { count: 10 },
                    thread: Some(bad_topic),
                    all: true,
                    output: tmp.path().join("neg_topic_export.json"),
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect_err("negative thread on export_chat must fail");
        assert!(
            matches!(exp_err, EngineError::InvalidInput(_)),
            "expected InvalidInput for export_chat thread={bad_topic}, got {exp_err:?}"
        );
    }

    // Preserve Go-compat Some(0) -> None omission on forward and upload.
    let fwd_zero = engine
        .submit_forward(
            ForwardOptions {
                from: vec!["https://t.me/topicval7601/10".into()],
                to: Some("topicval7601".into()),
                topic_id: Some(0),
                mode: ForwardMode::Direct,
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("topic_id=Some(0) on forward preserves Go-compat omission");
    assert_eq!(fwd_zero.forwarded_count, 1);
    let recs = cluster.sent_records().await;
    assert_eq!(recs.len(), 1);
    assert!(!recs[0].has_reply_to, "topic_id=0 must omit ReplyTo");

    cluster.clear_sent_records().await;
    let up_zero_no_chat = engine
        .submit_upload(
            UploadOptions {
                paths: vec![sample_file],
                chat: None,
                topic_id: Some(0),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("topic_id=Some(0) with chat=None omits topic consistently");
    assert_eq!(up_zero_no_chat.uploaded.len(), 1);
    let up_recs = cluster.sent_records().await;
    assert_eq!(up_recs.len(), 1);
    assert!(!up_recs[0].has_reply_to);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn chat_users_hidden_participant_list_marks_buckets_skipped() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 5003,
            access_hash: 500_333,
            title: "Hidden Broadcast".into(),
            username: Some("hidden5003".into()),
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let users_out = tmp.path().join("users_hidden.json");
    let u_sum = engine
        .export_users(
            ChatUsersOptions {
                chat: "5003".into(),
                output: users_out,
                raw: false,
            },
            engine.cancel_token(),
        )
        .await
        .expect("export users hidden");
    assert_eq!(u_sum.users_count, 0);
    assert_eq!(u_sum.admins_count, 0);
    assert_eq!(
        u_sum.skipped_buckets,
        vec!["users", "admins"],
        "empty broadcast buckets must be marked skipped, got {:?}",
        u_sum.skipped_buckets
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn export_skips_service_only_page() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    // Megagroup for the GetReplies path (broadcast channels require a linked group).
    cluster
        .seed_channel(MockChannelSpec {
            id: 2101,
            access_hash: 210_111,
            title: "Thread Group".into(),
            username: Some("thread2101".into()),
            broadcast: false,
            megagroup: true,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    // One real message (51) followed by a full page of service-only entries:
    // a page that filters down to nothing is not EOF.
    for peer_id in [2001i64, 2101] {
        for i in 51..=151i32 {
            cluster
                .seed_message_rich(
                    MockMessageSpec {
                        id: i,
                        peer_id,
                        grouped_id: None,
                        text: format!("m{i}"),
                        file_id: 0,
                        file_name: String::new(),
                        dc_id: 1,
                    },
                    MockMessageExtras {
                        service: i > 51,
                        has_media: false,
                        reply_to_top_id: Some(42),
                        ..Default::default()
                    },
                )
                .await;
        }
    }
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    for (chat, thread) in [("testchannel", None), ("thread2101", Some(42))] {
        let out = tmp
            .path()
            .join(format!("export_service_{}.json", thread.unwrap_or(0)));
        let res = engine
            .export_chat(
                ChatExportOptions {
                    chat: Some(chat.into()),
                    export_type: ChatExportType::Last { count: 1 },
                    all: true,
                    thread,
                    output: out.clone(),
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect("export");
        assert_eq!(res.exported_count, 1, "chat {chat} thread {thread:?}");
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&out).expect("read")).expect("json");
        assert_eq!(parsed["messages"][0]["id"], 51);
    }
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
