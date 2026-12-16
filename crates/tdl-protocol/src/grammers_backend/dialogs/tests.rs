use super::*;
use crate::test_fixtures::{channel, user};

fn service_message(peer_id: tl::enums::Peer, id: i32, date: i32) -> tl::enums::Message {
    tl::enums::Message::Service(tl::types::MessageService {
        out: false,
        mentioned: false,
        media_unread: false,
        reactions_are_possible: false,
        silent: false,
        post: false,
        legacy: false,
        id,
        from_id: None,
        peer_id,
        saved_peer_id: None,
        reply_to: None,
        date,
        action: tl::enums::MessageAction::Empty,
        reactions: None,
        ttl_period: None,
    })
}

#[test]
fn unavailable_dialog_cursors_keep_type_and_hash_without_a_visible_summary() {
    let chats = index_chats(vec![
        tl::enums::Chat::Forbidden(tl::types::ChatForbidden {
            id: 7,
            title: "Group".into(),
        }),
        tl::enums::Chat::ChannelForbidden(tl::types::ChannelForbidden {
            broadcast: true,
            megagroup: false,
            monoforum: false,
            id: 7,
            access_hash: 777,
            title: "Channel".into(),
            until_date: None,
        }),
    ]);
    for (kind, access_hash, peer) in [
        (
            PeerIdKind::Chat,
            None,
            tl::enums::Peer::Chat(tl::types::PeerChat { chat_id: 7 }),
        ),
        (
            PeerIdKind::Channel,
            Some(777),
            tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 7 }),
        ),
    ] {
        let cursor = unavailable_dialog_cursor(&chats[&(kind, 7)]).expect("cursor");
        assert_eq!(
            cursor,
            PeerRefData {
                kind,
                id: 7,
                access_hash
            }
        );
        assert!(dialog_summary_for_peer(&peer, &HashMap::new(), &chats).is_none());
    }
}

#[test]
fn dialog_offset_date_matches_the_peer_when_message_ids_collide() {
    let user = PeerRefData {
        id: 7,
        kind: PeerIdKind::User,
        access_hash: Some(1),
    };
    let channel = PeerRefData {
        id: 9,
        kind: PeerIdKind::Channel,
        access_hash: Some(2),
    };
    // A private chat and a channel whose top messages share id 100, the channel's last.
    let messages = vec![
        service_message(
            tl::enums::Peer::User(tl::types::PeerUser { user_id: 7 }),
            100,
            1_000,
        ),
        service_message(
            tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 9 }),
            100,
            2_000,
        ),
    ];
    assert_eq!(top_message_date(&messages, &user, 100), Some(1_000));
    assert_eq!(top_message_date(&messages, &channel, 100), Some(2_000));
    assert_eq!(top_message_date(&messages, &channel, 101), None);
}

#[test]
fn basic_chat_and_channel_sharing_numeric_id_do_not_collide() {
    let shared_id = 42_000;
    let basic = tl::enums::Chat::Chat(tl::types::Chat {
        creator: false,
        left: false,
        deactivated: false,
        call_active: false,
        call_not_empty: false,
        noforwards: false,
        id: shared_id,
        title: "Basic Group".to_string(),
        photo: tl::enums::ChatPhoto::Empty,
        participants_count: 3,
        date: 100,
        version: 1,
        migrated_to: None,
        admin_rights: None,
        default_banned_rights: None,
    });
    let chan = tl::enums::Chat::Channel(tl::types::Channel {
        broadcast: true,
        noforwards: true,
        username: Some("bcast".to_string()),
        ..channel(shared_id, 999, "Broadcast Channel")
    });
    let chat_map = index_chats(vec![basic, chan]);
    let users = HashMap::new();
    let chat_summary = dialog_summary_for_peer(
        &tl::enums::Peer::Chat(tl::types::PeerChat { chat_id: shared_id }),
        &users,
        &chat_map,
    )
    .expect("basic group preserved");
    let chan_summary = dialog_summary_for_peer(
        &tl::enums::Peer::Channel(tl::types::PeerChannel {
            channel_id: shared_id,
        }),
        &users,
        &chat_map,
    )
    .expect("channel preserved");
    assert_eq!(chat_summary.peer.kind, PeerIdKind::Chat);
    assert_eq!(chat_summary.title, "Basic Group");
    assert_eq!(chan_summary.peer.kind, PeerIdKind::Channel);
    assert_eq!(chan_summary.title, "Broadcast Channel");
    assert!(chan_summary.noforwards);
}

fn test_tl_user(id: i64, username: &str, bot: bool) -> tl::enums::User {
    tl::enums::User::User(tl::types::User {
        first_name: Some(username.to_string()),
        username: Some(username.to_string()),
        bot,
        stories_unavailable: true,
        ..user(id, Some(id * 10))
    })
}

fn test_banned_rights() -> tl::enums::ChatBannedRights {
    tl::enums::ChatBannedRights::Rights(tl::types::ChatBannedRights {
        view_messages: true,
        send_messages: false,
        send_media: false,
        send_stickers: false,
        send_gifs: false,
        send_games: false,
        send_inline: false,
        embed_links: false,
        send_polls: false,
        change_info: false,
        invite_users: false,
        pin_messages: false,
        manage_topics: false,
        send_photos: false,
        send_videos: false,
        send_roundvideos: false,
        send_audios: false,
        send_voices: false,
        send_docs: false,
        send_plain: false,
        edit_rank: false,
        send_reactions: false,
        manage_linked_peers: false,
        until_date: 0,
    })
}

fn test_messages_chat_full(
    participants: tl::enums::ChatParticipants,
    users: Vec<tl::enums::User>,
) -> tl::types::messages::ChatFull {
    tl::types::messages::ChatFull {
        full_chat: tl::enums::ChatFull::Full(tl::types::ChatFull {
            can_set_username: false,
            has_scheduled: false,
            translations_disabled: false,
            has_welcome_messages: false,
            id: 50,
            about: String::new(),
            participants,
            chat_photo: None,
            notify_settings: tl::enums::PeerNotifySettings::Settings(
                tl::types::PeerNotifySettings {
                    show_previews: None,
                    silent: None,
                    mute_until: None,
                    ios_sound: None,
                    android_sound: None,
                    other_sound: None,
                    stories_muted: None,
                    stories_hide_sender: None,
                    stories_ios_sound: None,
                    stories_android_sound: None,
                    stories_other_sound: None,
                },
            ),
            exported_invite: None,
            bot_info: None,
            pinned_msg_id: None,
            folder_id: None,
            call: None,
            ttl_period: None,
            groupcall_default_join_as: None,
            theme_emoticon: None,
            requests_pending: None,
            recent_requesters: None,
            available_reactions: None,
            reactions_limit: None,
        }),
        chats: Vec::new(),
        users,
    }
}

#[test]
fn channel_participants_exclude_auxiliary_users_and_step_by_participants() {
    let batch = tl::types::channels::ChannelParticipants {
        count: 2,
        participants: vec![
            tl::enums::ChannelParticipant::Banned(tl::types::ChannelParticipantBanned {
                left: true,
                peer: tl::enums::Peer::User(tl::types::PeerUser { user_id: 10 }),
                kicked_by: 99,
                date: 100,
                banned_rights: test_banned_rights(),
                rank: None,
            }),
            tl::enums::ChannelParticipant::Left(tl::types::ChannelParticipantLeft {
                peer: tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 500 }),
            }),
        ],
        chats: Vec::new(),
        users: vec![
            test_tl_user(10, "banned_member", false),
            test_tl_user(99, "admin_kicker", false),
        ],
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let step = push_channel_participants(batch, &mut seen, &mut out);
    assert_eq!(step, 2);
    assert_eq!(out.iter().map(|u| u.id).collect::<Vec<_>>(), vec![10]);

    let empty_batch = tl::types::channels::ChannelParticipants {
        count: 2,
        participants: Vec::new(),
        chats: Vec::new(),
        users: vec![test_tl_user(77, "stray_aux", false)],
    };
    let step = push_channel_participants(empty_batch, &mut seen, &mut out);
    assert_eq!(step, 0);
    assert_eq!(out.iter().map(|u| u.id).collect::<Vec<_>>(), vec![10]);
}

#[test]
fn page_offsets_stop_at_end_or_overflow() {
    assert_eq!(next_page_offset(10, 3, 14), Some(13));
    for (offset, step, total) in [
        (0, 0, 10),
        (10, 3, 13),
        (10, 4, 13),
        (0, 1, -1),
        (0, usize::MAX, i32::MAX),
        (i32::MAX - 1, 2, i32::MAX),
    ] {
        assert_eq!(next_page_offset(offset, step, total), None);
    }
}

#[test]
fn filter_chat_users_enforces_membership_and_forbidden_participants() {
    let users = vec![
        test_tl_user(1, "creator", false),
        test_tl_user(2, "member_bot", true),
        test_tl_user(3, "aux_nonmember_bot", true),
        test_tl_user(2, "duplicate", false),
    ];
    let participants = tl::enums::ChatParticipants::Participants(tl::types::ChatParticipants {
        chat_id: 50,
        participants: vec![
            tl::enums::ChatParticipant::Creator(tl::types::ChatParticipantCreator {
                user_id: 1,
                rank: None,
            }),
            tl::enums::ChatParticipant::Participant(tl::types::ChatParticipant {
                user_id: 2,
                inviter_id: 3,
                date: 100,
                rank: None,
            }),
        ],
        version: 1,
    });

    for (filter, ids) in [
        (ParticipantFilter::Default, vec![1, 2]),
        (ParticipantFilter::Bots, vec![2]),
        (ParticipantFilter::Admins, vec![1]),
        (
            ParticipantFilter::Search {
                query: " MEMBER_BOT ".into(),
            },
            vec![2],
        ),
        (ParticipantFilter::Search { query: " ".into() }, vec![1, 2]),
        (
            ParticipantFilter::Search {
                query: "aux".into(),
            },
            vec![],
        ),
        (
            ParticipantFilter::Banned {
                query: String::new(),
            },
            vec![],
        ),
        (
            ParticipantFilter::Kicked {
                query: String::new(),
            },
            vec![],
        ),
    ] {
        let full = test_messages_chat_full(participants.clone(), users.clone());
        let visible = filter_chat_users(full, &filter).expect("visible members");
        assert_eq!(
            visible.iter().map(|u| u.id).collect::<Vec<_>>(),
            ids,
            "{filter:?}"
        );
    }

    let forbidden = tl::enums::ChatParticipants::Forbidden(tl::types::ChatParticipantsForbidden {
        chat_id: 50,
        self_participant: None,
    });
    let full = test_messages_chat_full(forbidden, users);
    assert!(matches!(
        filter_chat_users(full, &ParticipantFilter::Default),
        Err(ProtocolError::PermissionDenied(_))
    ));
}

#[test]
fn next_dialog_cursor_falls_back_to_last_dated_dialog_on_empty_trailing_top_message() {
    let p1 = PeerRefData {
        kind: PeerIdKind::User,
        id: 1,
        access_hash: Some(10),
    };
    let p2 = PeerRefData {
        kind: PeerIdKind::User,
        id: 2,
        access_hash: Some(20),
    };

    // Page 1 (prev_offset_date = 0): trailing dialog undated, earlier dialog dated -> advances.
    assert_eq!(
        next_dialog_cursor(Some((1_700, 99, p1.clone())), Some((100, p2.clone())), 0),
        Some((1_700, 99, p1.clone()))
    );
    // Page 2 (prev_offset_date = 2_000): prefers page 2's dated dialog over stale prev_offset_date.
    assert_eq!(
        next_dialog_cursor(
            Some((1_700, 99, p1.clone())),
            Some((100, p2.clone())),
            2_000
        ),
        Some((1_700, 99, p1))
    );
    // Page 2 with zero dated dialogs: preserves prev_offset_date with trailing peer.
    assert_eq!(
        next_dialog_cursor(None, Some((100, p2.clone())), 2_000),
        Some((2_000, 100, p2.clone()))
    );
    // Page 1 with zero dated dialogs: stops instead of resetting offset_date to 0.
    assert_eq!(next_dialog_cursor(None, Some((100, p2.clone())), 0), None);
    // Non-positive dates never reset offset_date to 0.
    assert_eq!(
        next_dialog_cursor(Some((0, 99, p2.clone())), Some((100, p2.clone())), 0),
        None
    );
    assert_eq!(
        next_dialog_cursor(Some((-5, 99, p2.clone())), Some((100, p2.clone())), 2_000),
        Some((2_000, 100, p2))
    );
}

#[test]
fn next_forum_topic_cursor_keeps_live_topic_over_trailing_deleted() {
    // Trailing Deleted topic must not overwrite an earlier valid live Topic cursor.
    assert_eq!(
        next_forum_topic_cursor(Some((1_700, 50, 10)), Some(11), 0, 0),
        Some((1_700, 50, 10))
    );
    // All-deleted page still advances by offset_topic while preserving prev date/id.
    assert_eq!(
        next_forum_topic_cursor(None, Some(11), 1_600, 40),
        Some((1_600, 40, 11))
    );
    assert_eq!(next_forum_topic_cursor(None, None, 1_600, 40), None);
}
