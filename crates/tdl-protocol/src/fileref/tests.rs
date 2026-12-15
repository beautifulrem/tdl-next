use grammers_mtsender::{ConnectionParams, SenderPool};

use super::*;
use crate::session::TdlSession;

#[tokio::test]
async fn invalid_origin_ref_returns_explicit_error_not_empty_vec() {
    let session = std::sync::Arc::new(TdlSession::new(1));
    let pool = SenderPool::with_configuration(
        std::sync::Arc::new(session.adapter()),
        2040,
        ConnectionParams::default(),
    );
    let handle = MainHandle::for_test(
        pool.handle.thin.clone(),
        session,
        crate::grammers_backend::BackendConfig::default(),
    );
    drop(pool.runner);

    let err_unknown = refresh_origin_media(&handle, 1, &OriginRef::Unknown, None)
        .await
        .expect_err("Unknown refresh should error explicitly");
    assert!(matches!(err_unknown, ProtocolError::FileReferenceExpired));

    let err_user = refresh_origin_media(
        &handle,
        1,
        &OriginRef::UserProfile {
            user: PeerRefData {
                id: 42,
                kind: PeerIdKind::Channel,
                access_hash: Some(77),
            },
        },
        None,
    )
    .await
    .expect_err("UserProfile with non-User peer should error explicitly");
    assert!(matches!(err_user, ProtocolError::InvalidLink(_)));

    let err_chat = refresh_origin_media(
        &handle,
        1,
        &OriginRef::ChatPhoto {
            chat: PeerRefData {
                id: 99,
                kind: PeerIdKind::User,
                access_hash: Some(123),
            },
        },
        None,
    )
    .await
    .expect_err("ChatPhoto with User peer should error explicitly");
    assert!(matches!(err_chat, ProtocolError::InvalidLink(_)));
}

#[test]
fn entities_drop_unsupported_variants() {
    let raw = vec![
        tl::enums::MessageEntity::Bold(tl::types::MessageEntityBold {
            offset: 0,
            length: 4,
        }),
        tl::enums::MessageEntity::Mention(tl::types::MessageEntityMention {
            offset: 5,
            length: 6,
        }),
        tl::enums::MessageEntity::Hashtag(tl::types::MessageEntityHashtag {
            offset: 12,
            length: 5,
        }),
        tl::enums::MessageEntity::Url(tl::types::MessageEntityUrl {
            offset: 18,
            length: 12,
        }),
    ];
    let session = crate::session::TdlSession::new(2);
    let parsed = from_tl_entities(&raw);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].kind, MessageEntityKind::Bold);
    assert_eq!(to_tl_entities(&parsed, &session).len(), 1);
}

#[test]
fn outbound_mention_name_emits_input_entity_with_cached_access_hash() {
    let session = crate::session::TdlSession::new(2);
    session.seed_peer(PeerRefData {
        id: 42,
        kind: PeerIdKind::User,
        access_hash: Some(987_654),
    });

    let entities = vec![
        MessageEntityData {
            offset: 0,
            length: 5,
            kind: MessageEntityKind::MentionName { user_id: 42 },
        },
        MessageEntityData {
            offset: 6,
            length: 3,
            kind: MessageEntityKind::MentionName { user_id: 99 },
        },
    ];
    let tl_entities = to_tl_entities(&entities, &session);
    assert_eq!(
        tl_entities,
        vec![
            tl::enums::MessageEntity::InputMessageEntityMentionName(
                tl::types::InputMessageEntityMentionName {
                    offset: 0,
                    length: 5,
                    user_id: tl::enums::InputUser::User(tl::types::InputUser {
                        user_id: 42,
                        access_hash: 987_654,
                    }),
                },
            ),
            tl::enums::MessageEntity::InputMessageEntityMentionName(
                tl::types::InputMessageEntityMentionName {
                    offset: 6,
                    length: 3,
                    user_id: tl::enums::InputUser::User(tl::types::InputUser {
                        user_id: 99,
                        access_hash: 0,
                    }),
                },
            ),
        ]
    );
}

fn dummy_tl_user(id: i64, access_hash: Option<i64>, min: bool) -> tl::enums::User {
    tl::enums::User::User(tl::types::User {
        is_self: false,
        contact: false,
        mutual_contact: false,
        deleted: false,
        bot: false,
        bot_chat_history: false,
        bot_nochats: false,
        verified: false,
        restricted: false,
        min,
        bot_inline_geo: false,
        support: false,
        scam: false,
        apply_min_photo: false,
        fake: false,
        bot_attach_menu: false,
        premium: false,
        attach_menu_enabled: false,
        bot_can_edit: false,
        close_friend: false,
        stories_hidden: false,
        stories_unavailable: false,
        contact_require_premium: false,
        bot_business: false,
        bot_has_main_app: false,
        bot_forum_view: false,
        bot_forum_can_manage_topics: false,
        bot_can_manage_bots: false,
        bot_guestchat: false,
        bot_guard: false,
        bot_forum_sidebar: false,
        id,
        access_hash,
        first_name: None,
        last_name: None,
        username: None,
        phone: None,
        photo: None,
        status: None,
        bot_info_version: None,
        restriction_reason: None,
        bot_inline_placeholder: None,
        lang_code: None,
        emoji_status: None,
        usernames: None,
        stories_max_id: None,
        color: None,
        profile_color: None,
        bot_active_users: None,
        bot_verification_icon: None,
        send_paid_messages_stars: None,
        linked_community_id: None,
    })
}

#[test]
fn extract_messages_seeds_only_non_min_mentioned_users_for_outbound_entities() {
    let session = crate::session::TdlSession::new(2);
    let peer = PeerRefData {
        id: 1001,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    let raw = tl::enums::messages::Messages::Messages(tl::types::messages::Messages {
        messages: vec![tl::enums::Message::Message(tl::types::Message {
            out: false,
            mentioned: false,
            media_unread: false,
            silent: false,
            post: false,
            from_scheduled: false,
            legacy: false,
            edit_hide: false,
            pinned: false,
            noforwards: false,
            invert_media: false,
            offline: false,
            video_processing_pending: false,
            paid_suggested_post_stars: false,
            paid_suggested_post_ton: false,
            id: 7,
            from_id: None,
            from_boosts_applied: None,
            saved_peer_id: None,
            peer_id: tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 1001 }),
            fwd_from: None,
            via_bot_id: None,
            via_business_bot_id: None,
            reply_to: None,
            date: 1_700_000_000,
            message: "hi alice bob".to_string(),
            media: None,
            reply_markup: None,
            entities: Some(vec![
                tl::enums::MessageEntity::MentionName(tl::types::MessageEntityMentionName {
                    offset: 3,
                    length: 5,
                    user_id: 42,
                }),
                tl::enums::MessageEntity::MentionName(tl::types::MessageEntityMentionName {
                    offset: 9,
                    length: 3,
                    user_id: 43,
                }),
            ]),
            views: None,
            forwards: None,
            replies: None,
            edit_date: None,
            post_author: None,
            grouped_id: None,
            reactions: None,
            restriction_reason: None,
            ttl_period: None,
            quick_reply_shortcut_id: None,
            effect: None,
            factcheck: None,
            report_delivery_until_date: None,
            paid_message_stars: None,
            suggested_post: None,
            schedule_repeat_period: None,
            summary_from_language: None,
            from_rank: None,
            guestchat_via_from: None,
            rich_message: None,
        })],
        topics: Vec::new(),
        chats: Vec::new(),
        users: vec![
            dummy_tl_user(42, Some(111_222), false),
            dummy_tl_user(43, Some(333_444), true),
            dummy_tl_user(44, Some(555_666), false),
        ],
    });

    let msgs = extract_messages_from_tl(raw, &peer, &session);
    assert_eq!(msgs.len(), 1);
    assert_eq!(
        session
            .cached_peer(PeerIdKind::User, 42)
            .and_then(|p| p.access_hash),
        Some(111_222)
    );
    assert!(session.cached_peer(PeerIdKind::User, 43).is_none());
    assert!(session.cached_peer(PeerIdKind::User, 44).is_none());

    let outbound = to_tl_entities(&msgs[0].entities, &session);
    assert_eq!(
        outbound,
        vec![
            tl::enums::MessageEntity::InputMessageEntityMentionName(
                tl::types::InputMessageEntityMentionName {
                    offset: 3,
                    length: 5,
                    user_id: tl::enums::InputUser::User(tl::types::InputUser {
                        user_id: 42,
                        access_hash: 111_222,
                    }),
                },
            ),
            tl::enums::MessageEntity::InputMessageEntityMentionName(
                tl::types::InputMessageEntityMentionName {
                    offset: 9,
                    length: 3,
                    user_id: tl::enums::InputUser::User(tl::types::InputUser {
                        user_id: 43,
                        access_hash: 0,
                    }),
                },
            ),
        ]
    );
}

#[test]
fn extract_messages_resolves_cross_peer_channel_replies_and_media_origin() {
    let session = crate::session::TdlSession::new(2);
    let broadcast_channel = PeerRefData {
        id: 1001,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    let linked_channel = tl::enums::Chat::Channel(tl::types::Channel {
        creator: false,
        left: false,
        broadcast: false,
        verified: false,
        megagroup: true,
        restricted: false,
        signatures: false,
        min: false,
        scam: false,
        has_link: true,
        has_geo: false,
        slowmode_enabled: false,
        call_active: false,
        call_not_empty: false,
        fake: false,
        gigagroup: false,
        noforwards: false,
        join_to_send: false,
        join_request: false,
        forum: false,
        stories_hidden: false,
        stories_hidden_min: false,
        stories_unavailable: false,
        signature_profiles: false,
        autotranslation: false,
        broadcast_messages_allowed: false,
        monoforum: false,
        forum_tabs: false,
        in_news: false,
        forum_sidebar: false,
        id: 2002,
        access_hash: Some(888_999),
        title: "Discussion".to_string(),
        username: None,
        photo: tl::enums::ChatPhoto::Empty,
        date: 200,
        restriction_reason: None,
        admin_rights: None,
        banned_rights: None,
        default_banned_rights: None,
        participants_count: None,
        usernames: None,
        stories_max_id: None,
        color: None,
        profile_color: None,
        emoji_status: None,
        level: None,
        subscription_until_date: None,
        bot_verification_icon: None,
        send_paid_messages_stars: None,
        linked_monoforum_id: None,
        linked_community_id: None,
        pinned_msg_id: None,
    });
    let doc = tl::enums::Document::Document(tl::types::Document {
        id: 9001,
        access_hash: 4242,
        file_reference: vec![1, 2, 3],
        date: 1_700_000_000,
        mime_type: "application/octet-stream".to_string(),
        size: 1024,
        thumbs: None,
        video_thumbs: None,
        dc_id: 2,
        attributes: vec![tl::enums::DocumentAttribute::Filename(
            tl::types::DocumentAttributeFilename {
                file_name: "reply.bin".to_string(),
            },
        )],
    });
    let raw =
        tl::enums::messages::Messages::ChannelMessages(tl::types::messages::ChannelMessages {
            inexact: false,
            pts: 1,
            count: 1,
            offset_id_offset: None,
            messages: vec![tl::enums::Message::Message(tl::types::Message {
                out: false,
                mentioned: false,
                media_unread: false,
                silent: false,
                post: false,
                from_scheduled: false,
                legacy: false,
                edit_hide: false,
                pinned: false,
                noforwards: false,
                invert_media: false,
                offline: false,
                video_processing_pending: false,
                paid_suggested_post_stars: false,
                paid_suggested_post_ton: false,
                id: 77,
                from_id: None,
                from_boosts_applied: None,
                saved_peer_id: None,
                peer_id: tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 2002 }),
                fwd_from: None,
                via_bot_id: None,
                via_business_bot_id: None,
                reply_to: None,
                date: 1_700_000_000,
                message: "comment".to_string(),
                media: Some(tl::enums::MessageMedia::Document(
                    tl::types::MessageMediaDocument {
                        nopremium: false,
                        spoiler: false,
                        video: false,
                        round: false,
                        voice: false,
                        document: Some(doc),
                        alt_documents: None,
                        video_cover: None,
                        video_timestamp: None,
                        ttl_seconds: None,
                    },
                )),
                reply_markup: None,
                entities: None,
                views: None,
                forwards: None,
                replies: None,
                edit_date: None,
                post_author: None,
                grouped_id: None,
                reactions: None,
                restriction_reason: None,
                ttl_period: None,
                quick_reply_shortcut_id: None,
                effect: None,
                factcheck: None,
                report_delivery_until_date: None,
                paid_message_stars: None,
                suggested_post: None,
                schedule_repeat_period: None,
                summary_from_language: None,
                from_rank: None,
                guestchat_via_from: None,
                rich_message: None,
            })],
            topics: Vec::new(),
            chats: vec![linked_channel],
            users: Vec::new(),
        });

    let msgs = extract_messages_from_tl(raw, &broadcast_channel, &session);
    let expected_linked = PeerRefData {
        id: 2002,
        kind: PeerIdKind::Channel,
        access_hash: Some(888_999),
    };
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].peer, expected_linked);
    let media = msgs[0].media.as_ref().expect("media extracted");
    assert_eq!(
        media.origin,
        OriginRef::Message {
            peer: expected_linked.clone(),
            message_id: 77,
        }
    );
    assert_eq!(
        session.cached_peer(PeerIdKind::Channel, 2002),
        Some(expected_linked)
    );
}

#[test]
fn select_largest_photo_size_prefers_max_area_and_falls_back_to_cached() {
    let unsorted = vec![
        tl::enums::PhotoSize::Size(tl::types::PhotoSize {
            r#type: "y".to_string(),
            w: 1280,
            h: 720,
            size: 50_000,
        }),
        tl::enums::PhotoSize::Size(tl::types::PhotoSize {
            r#type: "s".to_string(),
            w: 100,
            h: 100,
            size: 1_500,
        }),
    ];
    assert_eq!(
        select_largest_photo_size(&unsorted),
        ("y".to_string(), Some(50_000))
    );

    let cached_only = vec![tl::enums::PhotoSize::PhotoCachedSize(
        tl::types::PhotoCachedSize {
            r#type: "m".to_string(),
            w: 320,
            h: 240,
            bytes: vec![0u8; 42],
        },
    )];
    assert_eq!(
        select_largest_photo_size(&cached_only),
        ("m".to_string(), Some(42))
    );
}
