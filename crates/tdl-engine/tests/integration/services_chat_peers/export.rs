use super::*;

async fn linked_forum() -> MockTelegramCluster {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            5001,
            500_111,
            "Broadcast News",
            Some("news5001"),
        ))
        .await;
    cluster
        .seed_channel(MockChannelSpec {
            forum: true,
            ..MockChannelSpec::megagroup(5002, 500_222, "Forum Group", Some("forum5002"))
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
}

#[tokio::test]
async fn chat_list_includes_forum_topics_but_skips_blocked_and_forbidden_chats() {
    let cluster = linked_forum().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            5003,
            500_333,
            "Blocked Channel",
            None,
        ))
        .await;
    cluster.seed_blocked_peer(3, 5003).await;
    cluster.seed_forbidden_channel(5004, "Forbidden").await;
    let (_tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let all_chats = engine
        .list_chats(None, None, &engine.cancel_token())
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
    assert!(format_chats_json(&all_chats).is_ok());
    assert!(format_chats_jsonl(&all_chats).is_ok());
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[test]
fn chat_table_keeps_multiline_cjk_names_in_a_single_row() {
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
}

#[tokio::test]
async fn export_short_id_batch_and_latest_replies_from_the_linked_forum() {
    let cluster = linked_forum().await;
    // The post and its replies have independent message IDs in different peers.
    // ID 13 is missing and ID 15 is a service message.
    for (peer_id, i) in (1..=12i32)
        .chain(14..=16)
        .map(|i| (5001, i))
        .chain((10..=12).map(|i| (5002, i)))
    {
        let has_media = i % 2 == 0;
        let reply_top = (peer_id == 5002).then_some(77);
        cluster
            .seed_message_rich(
                MockMessageSpec::new(peer_id, i, format!("msg {i}"))
                    .with_file(7000 + i64::from(i), format!("file_{i}.bin")),
                MockMessageExtras {
                    date: Some(1_700_000_000 + i * 10),
                    service: i == 15,
                    has_media,
                    reply_to_top_id: reply_top,
                    ..Default::default()
                },
            )
            .await;
    }

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;

    let output = tmp.path().join("export_all.json");
    let export = |export_type| {
        engine.export_chat(
            ChatExportOptions {
                chat: Some("5001".into()),
                export_type,
                all: true,
                with_content: true,
                raw: true,
                output: output.clone(),
                ..Default::default()
            },
            engine.cancel_token(),
        )
    };
    let ids = |a, b| ChatExportType::Id {
        min_id: Some(a),
        max_id: Some(b),
    };
    let time = |a, b| ChatExportType::Time {
        start: Some(a),
        end: Some(b),
    };
    let expected = (3..=10).rev().collect::<Vec<_>>();
    for range in [ids(3, 10), ids(10, 3), time(1_700_000_100, 1_700_000_030)] {
        let summary = export(range).await.expect("inclusive range");
        assert_eq!(summary.chat_id, 5001);
        assert_eq!(summary.exported_count, expected.len());
        let parsed = read_export(&output);
        assert_eq!(parsed["id"], 5001);
        assert_eq!(parsed["type"], "channel");
        let messages = parsed["messages"].as_array().expect("messages");
        let actual: Vec<_> = messages
            .iter()
            .map(|m| m["id"].as_i64().expect("id"))
            .collect();
        assert_eq!(actual, expected, "{range:?}");
        assert!(messages[0]["raw"].is_object());
        assert!(messages[0]["text"].is_string());
    }
    for (start, end, count) in [(1, 10, 10), (13, 14, 1), (15, 16, 1)] {
        cluster.clear_audit_log().await;
        let summary = export(ids(start, end)).await.expect("bounded export");
        assert_eq!(summary.exported_count, count);
        let log = cluster.audit_log().await;
        assert_eq!(
            log.iter()
                .filter(|r| r.rpc_name == "messages.getHistory")
                .count(),
            1,
            "no request after reaching or crossing ID {start}"
        );
    }
    let previous = std::fs::read(&output).expect("good export");
    for bad in [ids(-1, 3), ids(3, -1), ChatExportType::Last { count: 0 }] {
        assert!(
            matches!(export(bad).await, Err(EngineError::InvalidInput(_))),
            "{bad:?}"
        );
        assert_eq!(std::fs::read(&output).expect("output preserved"), previous);
    }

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
    let parsed_topic = read_export(export_topic_path);
    assert_eq!(parsed_topic["type"], "channel"); // linked megagroup exports as channel kind
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn export_id_range_stops_on_trailing_service_boundary_in_one_rpc() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            5011,
            501_111,
            "Service Tail",
            Some("servicetail5011"),
        ))
        .await;
    for (id, service) in [(15, true), (16, false)] {
        cluster
            .seed_message_rich(
                MockMessageSpec::new(5011, id, format!("msg {id}")),
                MockMessageExtras {
                    date: Some(1_700_000_000 + id * 10),
                    service,
                    has_media: false,
                    ..Default::default()
                },
            )
            .await;
    }

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let output = tmp.path().join("trailing_service.json");
    cluster.clear_audit_log().await;

    let summary = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("5011".into()),
                export_type: ChatExportType::Id {
                    min_id: Some(15),
                    max_id: Some(16),
                },
                all: true,
                output: output.clone(),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("bounded export");
    assert_eq!(summary.exported_count, 1);
    let parsed = read_export(&output);
    let ids: Vec<_> = parsed["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|m| m["id"].as_i64().expect("id"))
        .collect();
    assert_eq!(ids, vec![16]);

    let history_rpcs = cluster
        .audit_log()
        .await
        .into_iter()
        .filter(|r| r.rpc_name == "messages.getHistory")
        .count();
    assert_eq!(history_rpcs, 1, "must stop on trailing Service(15)");

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn export_id_range_survives_fault_on_second_history_rpc_at_service_boundary() {
    use tdl_testkit::{GenericFaultAction, GenericFaultRule};

    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            5012,
            501_222,
            "Service Fault",
            Some("servicefault5012"),
        ))
        .await;
    for (id, service) in [(15, true), (16, false)] {
        cluster
            .seed_message_rich(
                MockMessageSpec::new(5012, id, format!("msg {id}")),
                MockMessageExtras {
                    date: Some(1_700_000_000 + id * 10),
                    service,
                    has_media: false,
                    ..Default::default()
                },
            )
            .await;
    }

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    cluster
        .faults
        .update(|f| {
            f.generic_rules.push(GenericFaultRule {
                code: 0,
                message: String::new(),
                ..GenericFaultRule::new("messages.getHistory", GenericFaultAction::Pass)
            });
            f.generic_rules.push(GenericFaultRule {
                code: 500,
                message: "INTERNAL".to_string(),
                ..GenericFaultRule::new("messages.getHistory", GenericFaultAction::RpcError)
            });
        })
        .await;

    let output = tmp.path().join("service_fault.json");
    cluster.clear_audit_log().await;

    let summary = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("5012".into()),
                export_type: ChatExportType::Id {
                    min_id: Some(15),
                    max_id: Some(16),
                },
                all: true,
                output: output.clone(),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("export must not issue a second getHistory RPC");
    assert_eq!(summary.exported_count, 1);
    assert!(output.exists(), "export file must be saved");
    let parsed = read_export(&output);
    let ids: Vec<_> = parsed["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|m| m["id"].as_i64().expect("id"))
        .collect();
    assert_eq!(ids, vec![16]);

    let history_rpcs = cluster
        .audit_log()
        .await
        .into_iter()
        .filter(|r| r.rpc_name == "messages.getHistory")
        .count();
    assert_eq!(history_rpcs, 1);

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn export_id_range_from_zero_stops_at_message_id_one_in_one_rpc() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            5013,
            501_333,
            "Min Zero",
            Some("minzero5013"),
        ))
        .await;
    for id in 1..=3i32 {
        cluster
            .seed_message_rich(
                MockMessageSpec::new(5013, id, format!("msg {id}")),
                MockMessageExtras {
                    date: Some(1_700_000_000 + id * 10),
                    has_media: false,
                    ..Default::default()
                },
            )
            .await;
    }

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let output = tmp.path().join("min_zero.json");
    cluster.clear_audit_log().await;

    let summary = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("5013".into()),
                export_type: ChatExportType::Id {
                    min_id: Some(0),
                    max_id: Some(3),
                },
                all: true,
                output: output.clone(),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("min_id=0 export");
    assert_eq!(summary.exported_count, 3);
    let parsed = read_export(&output);
    let ids: Vec<_> = parsed["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|m| m["id"].as_i64().expect("id"))
        .collect();
    assert_eq!(ids, vec![3, 2, 1]);

    let history_rpcs = cluster
        .audit_log()
        .await
        .into_iter()
        .filter(|r| r.rpc_name == "messages.getHistory")
        .count();
    assert_eq!(history_rpcs, 1, "must stop at message ID 1");

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn export_full_page_ending_on_service_boundary_stops_in_one_rpc() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(
            5014,
            501_444,
            "Full Page Service Tail",
            Some("fullpageservice5014"),
        ))
        .await;
    for id in 1..=114i32 {
        cluster
            .seed_message_rich(
                MockMessageSpec::new(5014, id, format!("msg {id}")),
                MockMessageExtras {
                    date: Some(1_700_000_000 + id * 10),
                    service: id == 15,
                    has_media: false,
                    ..Default::default()
                },
            )
            .await;
    }

    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
    let output = tmp.path().join("full_page_service.json");
    cluster.clear_audit_log().await;

    let summary = engine
        .export_chat(
            ChatExportOptions {
                chat: Some("5014".into()),
                export_type: ChatExportType::Id {
                    min_id: Some(15),
                    max_id: Some(114),
                },
                all: true,
                output: output.clone(),
                ..Default::default()
            },
            engine.cancel_token(),
        )
        .await
        .expect("full page service tail export");
    assert_eq!(summary.exported_count, 99);
    let parsed = read_export(&output);
    let ids: Vec<_> = parsed["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|m| m["id"].as_i64().expect("id"))
        .collect();
    let expected: Vec<i64> = (16..=114).rev().collect();
    assert_eq!(ids, expected);

    let history_rpcs = cluster
        .audit_log()
        .await
        .into_iter()
        .filter(|r| r.rpc_name == "messages.getHistory")
        .count();
    assert_eq!(
        history_rpcs, 1,
        "100-item page ending on Service(15) must stop without a second RPC"
    );

    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}

#[tokio::test]
async fn export_users_skips_inaccessible_buckets_and_rejects_a_user_peer() {
    let cluster = linked_forum().await;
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
    let (tmp, engine, backend) = setup_engine(&cluster, AppConfig::default()).await;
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
    let u_json = read_export(users_out);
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
            forum: true,
            ..MockChannelSpec::megagroup(
                7601,
                760_111,
                "Topic Validation Forum",
                Some("topicval7601"),
            )
        })
        .await;
    cluster
        .seed_message_rich(
            MockMessageSpec::new(7601, 10, "forum root msg"),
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
        .seed_channel(MockChannelSpec::broadcast(
            5003,
            500_333,
            "Hidden Broadcast",
            Some("hidden5003"),
        ))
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
        .seed_channel(MockChannelSpec::megagroup(
            2101,
            210_111,
            "Thread Group",
            Some("thread2101"),
        ))
        .await;
    // One real message (51) followed by a full page of service-only entries:
    // a page that filters down to nothing is not EOF.
    for peer_id in [2001i64, 2101] {
        for i in 51..=151i32 {
            cluster
                .seed_message_rich(
                    MockMessageSpec::new(peer_id, i, format!("m{i}")),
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
        let parsed = read_export(&out);
        assert_eq!(parsed["messages"][0]["id"], 51);

        // The same raw page ends an ID range at 52 even though the entire
        // page was filtered out. Do not request ID 51 outside that range.
        cluster.clear_audit_log().await;
        let empty = engine
            .export_chat(
                ChatExportOptions {
                    chat: Some(chat.into()),
                    export_type: ChatExportType::Id {
                        min_id: Some(52),
                        max_id: Some(151),
                    },
                    all: true,
                    thread,
                    output: out.clone(),
                    ..Default::default()
                },
                engine.cancel_token(),
            )
            .await
            .expect("bounded service-only export");
        assert_eq!(empty.exported_count, 0);
        assert!(
            read_export(&out)["messages"]
                .as_array()
                .expect("messages")
                .is_empty()
        );
        let rpc = if thread.is_some() {
            "messages.getReplies"
        } else {
            "messages.getHistory"
        };
        assert_eq!(
            cluster
                .audit_log()
                .await
                .iter()
                .filter(|entry| entry.rpc_name == rpc)
                .count(),
            1,
            "do not fetch past the service-only {rpc} boundary"
        );
    }
    engine.shutdown().await.expect("shutdown");
    backend.shutdown().await;
}
