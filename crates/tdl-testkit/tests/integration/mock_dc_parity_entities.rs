use std::sync::Arc;

use grammers_crypto::AuthKey;
use ring::digest::{SHA256, digest};
use tdl_protocol::{
    AuthBackend, BackendConfig, ChatBackend, FileLocation, ForwardRequest, GrammersBackend,
    HistoryQuery, MediaPool, MessageEntityData, MessageEntityKind, MessageSender, OriginRef,
    ParticipantFilter, PeerIdKind, PeerRefData, ProtocolError, SendMediaRequest, SendTextRequest,
    UploadedFileDescriptor,
};
use tdl_testkit::crypto_server::{decode_plain_packet, encode_plain_packet};
use tdl_testkit::{
    GenericFaultAction, GenericFaultRule, MockChannelSpec, MockChatSpec, MockFileSeedOptions,
    MockForumTopicSpec, MockMessageExtras, MockMessageSpec, MockTelegramCluster, MockUserSpec,
};

use crate::common::connect;

#[tokio::test]
async fn history_offsets_count_entries_before_filtering_by_id() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_default_e2e().await;
    let peer = PeerRefData {
        id: 2001,
        kind: PeerIdKind::Channel,
        access_hash: Some(222_233_334_444),
    };
    for id in [11, 42, 43, 500, 800, 900] {
        cluster
            .seed_message_rich(
                MockMessageSpec::new(peer.id, id, id.to_string()),
                MockMessageExtras {
                    reply_to_msg_id: Some(10),
                    has_media: false,
                    service: id == 900,
                    ..Default::default()
                },
            )
            .await;
    }
    let backend = connect(&cluster).await;
    for (offset_id, add_offset, limit, min_id, expected) in [
        (11, -3, 3, 11, vec![43, 42]),
        (42, -3, 3, 0, vec![500, 43, 42]),
        (43, 1, 2, 0, vec![11, 10]),
        (42, 0, 2, 10, vec![11]),
        (900, -10, 10, 900, vec![]),
        // Begin with only a service message, then advance without shifting again.
        (500, -3, 1, 0, vec![800]),
    ] {
        let rows = backend
            .get_history(
                &peer,
                HistoryQuery {
                    offset_id,
                    add_offset,
                    limit,
                    min_id,
                    ..Default::default()
                },
            )
            .await
            .expect("history");
        assert_eq!(rows.iter().map(|m| m.id).collect::<Vec<_>>(), expected);
    }
    let replies = backend
        .get_replies(
            &peer,
            10,
            HistoryQuery {
                offset_id: 11,
                add_offset: -3,
                limit: 3,
                min_id: 11,
                ..Default::default()
            },
        )
        .await
        .expect("relative replies");
    assert_eq!(replies.iter().map(|m| m.id).collect::<Vec<_>>(), [43, 42]);
    backend.shutdown().await;
}

#[tokio::test]
async fn dialog_pagination_continues_past_a_full_page_of_forbidden_channels() {
    let cluster = MockTelegramCluster::start().await;
    for id in 1..=100 {
        cluster.seed_forbidden_channel(id, "Unavailable").await;
    }
    cluster
        .seed_channel(MockChannelSpec::broadcast(101, 1010, "Visible", None))
        .await;
    let session = cluster.build_client_session();
    let backend = GrammersBackend::connect(session.clone(), BackendConfig::default())
        .await
        .expect("connect");
    let dialogs = backend.list_dialogs().await.expect("list dialogs");
    assert_eq!(dialogs.len(), 1);
    assert_eq!(dialogs[0].peer.id, 101);
    assert_eq!(dialogs[0].title, "Visible");
    let cached: Vec<_> = session
        .export_snapshot()
        .peers
        .into_iter()
        .filter(|p| p.kind == PeerIdKind::Channel)
        .map(|p| p.id)
        .collect();
    assert_eq!(cached, vec![101]);
    backend.shutdown().await;
}

#[tokio::test]
async fn message_ids_in_private_dialogs_do_not_match_channel_messages() {
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec::broadcast(100, 1000, "News", None))
        .await;
    cluster.seed_user(named_user(200, 2000, "Contact")).await;
    for (peer_id, text) in [(100, "channel"), (200, "private")] {
        cluster
            .seed_message(MockMessageSpec::new(peer_id, 7, text))
            .await;
    }
    cluster.seed_user(named_user(100, 1001, "Same ID")).await;
    let backend = connect(&cluster).await;
    for (kind, id, text) in [
        (PeerIdKind::User, 200, "private"),
        (PeerIdKind::Channel, 100, "channel"),
    ] {
        let peer = PeerRefData {
            id,
            kind,
            access_hash: Some(id * 10),
        };
        let messages = backend
            .get_messages(&peer, &[7])
            .await
            .expect("get messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text, text);
        let history = backend
            .get_history(&peer, HistoryQuery::default())
            .await
            .expect("history");
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].text, text);
    }
    let private = PeerRefData {
        id: 100,
        kind: PeerIdKind::User,
        access_hash: Some(1001),
    };
    let history = backend
        .get_history(&private, HistoryQuery::default())
        .await
        .expect("user history");
    assert!(
        history.is_empty(),
        "channel posts leaked into a same-numbered user dialog"
    );
    cluster
        .seed_chat(MockChatSpec {
            id: 100,
            title: "Private group".into(),
            noforwards: true,
            photo_id: None,
        })
        .await;
    let forward = |kind| ForwardRequest {
        from: PeerRefData {
            id: 100,
            kind,
            access_hash: (kind != PeerIdKind::Chat).then_some(1000),
        },
        to: private.clone(),
        message_ids: vec![7],
        drop_author: false,
        drop_captions: false,
        silent: false,
        reply_to_topic_id: None,
    };
    backend
        .forward_messages(forward(PeerIdKind::Channel))
        .await
        .expect("the same-numbered group's setting does not apply to this channel");
    assert_eq!(
        backend
            .forward_messages(forward(PeerIdKind::Chat))
            .await
            .expect_err("restricted group"),
        ProtocolError::ForwardsRestricted
    );
    backend.shutdown().await;
}

fn named_user(id: i64, access_hash: i64, name: &str) -> MockUserSpec {
    MockUserSpec {
        id,
        access_hash,
        first_name: Some(name.into()),
        username: None,
        last_name: None,
        phone: None,
        photo_id: None,
    }
}

async fn seed_forum(cluster: &MockTelegramCluster) -> PeerRefData {
    cluster
        .seed_channel(MockChannelSpec {
            forum: true,
            ..MockChannelSpec::megagroup(701, 7010, "Forum Chan", Some("forum701"))
        })
        .await;
    let topic = |id, title: &str, date, pinned| MockForumTopicSpec {
        id,
        title: title.into(),
        top_message: id * 10,
        date,
        closed: false,
        pinned,
        hidden: false,
    };
    cluster
        .seed_forum_topics(
            701,
            vec![
                topic(10, "Announcements", 1_700_000_000, true),
                topic(20, "Rust Discussion", 1_700_000_010, false),
            ],
        )
        .await;
    PeerRefData {
        id: 701,
        kind: PeerIdKind::Channel,
        access_hash: Some(7010),
    }
}

#[tokio::test]
async fn default_history_returns_the_requested_user_or_chat() {
    let cluster = MockTelegramCluster::start().await;
    cluster.seed_user(named_user(502, 5020, "Bob")).await;
    cluster
        .seed_chat(MockChatSpec {
            id: 601,
            title: "Legacy Chat".to_string(),
            noforwards: false,
            photo_id: None,
        })
        .await;
    let backend = connect(&cluster).await;
    for (kind, id, access_hash, msg_id, text) in [
        (PeerIdKind::User, 502, Some(5020), 1, "dm message"),
        (PeerIdKind::Chat, 601, None, 2, "group message"),
    ] {
        cluster
            .seed_message_rich(
                MockMessageSpec::new(id, msg_id, text),
                MockMessageExtras {
                    has_media: false,
                    ..Default::default()
                },
            )
            .await;
        let peer = PeerRefData {
            id,
            kind,
            access_hash,
        };
        let messages = backend
            .get_history(&peer, HistoryQuery::default())
            .await
            .expect("history");
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!((message.peer.kind, message.peer.id), (kind, id));
        assert_eq!(message.text, text);
    }
    backend.shutdown().await;
}

#[tokio::test]
async fn forum_search_and_bots_filter_recent_participants() {
    let cluster = MockTelegramCluster::start().await;
    let chan_peer = seed_forum(&cluster).await;
    for (id, first, last, username, bot) in [
        (501, "Alice", "Helper", "alice_bot", true),
        (502, "Bob", "User", "bob_human", false),
    ] {
        cluster
            .seed_user_with_flags(
                MockUserSpec {
                    username: Some(username.into()),
                    last_name: Some(last.into()),
                    ..named_user(id, id * 10, first)
                },
                bot,
                false,
            )
            .await;
    }
    cluster
        .seed_channel_participants(chan_peer.id, "recent", vec![501, 502])
        .await;
    let backend = connect(&cluster).await;
    for (filter, expected) in [
        (
            ParticipantFilter::Search {
                query: "bob".into(),
            },
            vec![502],
        ),
        (
            ParticipantFilter::Search {
                query: "missing".into(),
            },
            vec![],
        ),
        (ParticipantFilter::Bots, vec![501]),
    ] {
        let found = backend
            .list_participants(&chan_peer, filter)
            .await
            .expect("participants");
        assert_eq!(found.iter().map(|u| u.id).collect::<Vec<_>>(), expected);
    }
    backend.shutdown().await;
}

#[tokio::test]
async fn forum_topics_text_forward_and_photo_preserve_replies_and_entities() {
    let cluster = MockTelegramCluster::start().await;
    let chan_peer = seed_forum(&cluster).await;
    let backend = connect(&cluster).await;
    let mut topics = backend
        .list_forum_topics(&chan_peer)
        .await
        .expect("forum topics");
    topics.sort_by_key(|t| t.id);
    assert_eq!(
        topics
            .iter()
            .map(|t| (t.id, t.title.as_str()))
            .collect::<Vec<_>>(),
        [(10, "Announcements"), (20, "Rust Discussion")]
    );

    // SendTextMessage with entities + ForwardMessages with reply_to_topic_id
    backend
        .send_text_message(SendTextRequest {
            target: chan_peer.clone(),
            text: "hello bold italic".to_string(),
            entities: vec![MessageEntityData {
                offset: 6,
                length: 4,
                kind: MessageEntityKind::Bold,
            }],
            reply_to_topic_id: Some(20),
            silent: true,
        })
        .await
        .expect("send text");

    backend
        .forward_messages(ForwardRequest {
            from: chan_peer.clone(),
            to: chan_peer.clone(),
            message_ids: vec![100],
            drop_author: false,
            drop_captions: false,
            silent: false,
            reply_to_topic_id: Some(20),
        })
        .await
        .expect("forward");

    let records = cluster.sent_records().await;
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].media_kind, "text");
    assert!(records[0].silent);
    assert_eq!(records[0].reply_to_msg_id, Some(20));
    assert_eq!(records[0].reply_to_top_id, None);
    assert_eq!(records[0].entities.len(), 1);
    assert_eq!(records[0].entities[0].kind, "bold");
    assert_eq!(records[0].entities[0].offset, 6);
    assert_eq!(records[0].entities[0].length, 4);
    assert_eq!(records[1].rpc_name, "messages.forwardMessages");
    assert_eq!(records[1].reply_to_top_id, Some(20));

    // SendMedia populates media_kind and entities
    let up_file_id = 88_001i64;
    let payload = vec![0xab; 1024];
    let up_lease = backend.acquire_lane(1).await.expect("upload lease");
    backend
        .save_file_part(&up_lease, up_file_id, 0, payload)
        .await
        .expect("save part");
    backend
        .send_media(SendMediaRequest {
            target: chan_peer,
            reply_to_topic_id: None,
            silent: false,
            items: vec![UploadedFileDescriptor {
                file_id: up_file_id,
                parts: 1,
                name: "pic.jpg".to_string(),
                md5_checksum: "d41d8cd98f00b204e9800998ecf8427e".to_string(),
                is_big: false,
                mime_type: "image/jpeg".to_string(),
                is_photo: true,
                caption: "look".to_string(),
                caption_entities: vec![MessageEntityData {
                    offset: 0,
                    length: 4,
                    kind: MessageEntityKind::Italic,
                }],
                thumb: None,
                video_meta: None,
                audio_meta: None,
                force_file: false,
            }],
        })
        .await
        .expect("send media");

    let records2 = cluster.sent_records().await;
    assert_eq!(records2.len(), 3);
    assert_eq!(records2[2].media_kind, "photo");
    assert_eq!(records2[2].entities[0].kind, "italic");

    backend.shutdown().await;
}

mod media_faults;
mod password;
