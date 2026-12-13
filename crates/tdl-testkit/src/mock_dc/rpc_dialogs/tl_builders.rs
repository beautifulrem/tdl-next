use grammers_tl_types as tl;
use tdl_protocol::PeerIdKind;

use crate::mock_dc::types::{MockChannelSpec, MockChatSpec, MockUserSpec};

pub(super) fn empty_notify_settings() -> tl::enums::PeerNotifySettings {
    tl::enums::PeerNotifySettings::Settings(tl::types::PeerNotifySettings {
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
    })
}

pub(in crate::mock_dc) fn extract_input_peer_id_with_self(
    peer: &tl::enums::InputPeer,
    self_uid: i64,
) -> Option<i64> {
    input_peer_key(peer, self_uid).map(|(_, id)| id)
}

pub(in crate::mock_dc) fn input_peer_key(
    peer: &tl::enums::InputPeer,
    self_uid: i64,
) -> Option<(PeerIdKind, i64)> {
    match peer {
        tl::enums::InputPeer::User(u) => Some((PeerIdKind::User, u.user_id)),
        tl::enums::InputPeer::Chat(c) => Some((PeerIdKind::Chat, c.chat_id)),
        tl::enums::InputPeer::Channel(c) => Some((PeerIdKind::Channel, c.channel_id)),
        tl::enums::InputPeer::UserFromMessage(u) => Some((PeerIdKind::User, u.user_id)),
        tl::enums::InputPeer::ChannelFromMessage(c) => Some((PeerIdKind::Channel, c.channel_id)),
        tl::enums::InputPeer::PeerSelf => Some((PeerIdKind::User, self_uid)),
        tl::enums::InputPeer::Empty => None,
    }
}

pub(super) fn build_forbidden_channel(id: i64, title: String) -> tl::enums::Chat {
    tl::enums::Chat::ChannelForbidden(tl::types::ChannelForbidden {
        broadcast: true,
        megagroup: false,
        monoforum: false,
        id,
        access_hash: 0,
        title,
        until_date: None,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
)]
pub(super) fn build_tl_message(
    id: i32,
    peer_id: tl::enums::Peer,
    from_id: Option<tl::enums::Peer>,
    reply_to: Option<tl::enums::MessageReplyHeader>,
    date: i32,
    message: String,
    media: Option<tl::enums::MessageMedia>,
    is_post: bool,
    noforwards: bool,
    views: Option<i32>,
    forwards: Option<i32>,
    grouped_id: Option<i64>,
) -> tl::enums::Message {
    tl::enums::Message::Message(tl::types::Message {
        out: false,
        mentioned: false,
        media_unread: false,
        silent: false,
        post: is_post,
        from_scheduled: false,
        legacy: false,
        edit_hide: false,
        pinned: false,
        noforwards,
        invert_media: false,
        offline: false,
        video_processing_pending: false,
        paid_suggested_post_stars: false,
        paid_suggested_post_ton: false,
        id,
        from_id,
        from_boosts_applied: None,
        from_rank: None,
        peer_id,
        saved_peer_id: None,
        fwd_from: None,
        via_bot_id: None,
        via_business_bot_id: None,
        guestchat_via_from: None,
        reply_to,
        date,
        message,
        media,
        reply_markup: None,
        entities: None,
        views,
        forwards,
        replies: None,
        edit_date: None,
        post_author: None,
        grouped_id,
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
        rich_message: None,
    })
}

pub(in crate::mock_dc) fn build_tl_user_with(
    spec: &MockUserSpec,
    is_self: bool,
    is_bot: bool,
) -> tl::enums::User {
    tl::enums::User::User(tl::types::User {
        is_self,
        contact: false,
        mutual_contact: false,
        deleted: false,
        bot: is_bot,
        bot_chat_history: false,
        bot_nochats: false,
        verified: false,
        restricted: false,
        min: false,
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
        stories_unavailable: true,
        contact_require_premium: false,
        bot_business: false,
        bot_has_main_app: false,
        bot_forum_view: false,
        bot_forum_can_manage_topics: false,
        bot_can_manage_bots: false,
        bot_guestchat: false,
        bot_guard: false,
        bot_forum_sidebar: false,
        id: spec.id,
        access_hash: Some(spec.access_hash),
        first_name: spec.first_name.clone(),
        last_name: spec.last_name.clone(),
        username: spec.username.clone(),
        phone: spec.phone.clone(),
        photo: spec.photo_id.map(|(photo_id, dc_id)| {
            tl::enums::UserProfilePhoto::Photo(tl::types::UserProfilePhoto {
                has_video: false,
                personal: false,
                photo_id,
                stripped_thumb: None,
                dc_id,
            })
        }),
        status: None,
        bot_info_version: is_bot.then_some(1),
        restriction_reason: None,
        bot_inline_placeholder: None,
        lang_code: Some("en".to_string()),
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

pub(in crate::mock_dc) fn build_tl_chat(spec: &MockChatSpec) -> tl::enums::Chat {
    let photo = match spec.photo_id {
        Some((photo_id, dc_id)) => tl::enums::ChatPhoto::Photo(tl::types::ChatPhoto {
            has_video: false,
            photo_id,
            stripped_thumb: None,
            dc_id,
        }),
        None => tl::enums::ChatPhoto::Empty,
    };
    tl::enums::Chat::Chat(tl::types::Chat {
        creator: false,
        left: false,
        deactivated: false,
        call_active: false,
        call_not_empty: false,
        noforwards: spec.noforwards,
        id: spec.id,
        title: spec.title.clone(),
        photo,
        participants_count: 10,
        date: 1_700_000_000,
        version: 1,
        migrated_to: None,
        admin_rights: None,
        default_banned_rights: None,
    })
}

pub(in crate::mock_dc) fn build_tl_channel(spec: &MockChannelSpec) -> tl::enums::Chat {
    let photo = match spec.photo_id {
        Some((photo_id, dc_id)) => tl::enums::ChatPhoto::Photo(tl::types::ChatPhoto {
            has_video: false,
            photo_id,
            stripped_thumb: None,
            dc_id,
        }),
        None => tl::enums::ChatPhoto::Empty,
    };
    tl::enums::Chat::Channel(tl::types::Channel {
        creator: false,
        left: false,
        broadcast: spec.broadcast,
        verified: false,
        megagroup: spec.megagroup,
        restricted: false,
        signatures: false,
        min: false,
        scam: false,
        has_link: false,
        has_geo: false,
        slowmode_enabled: false,
        call_active: false,
        call_not_empty: false,
        fake: false,
        gigagroup: false,
        noforwards: spec.noforwards,
        join_to_send: false,
        join_request: false,
        forum: spec.forum,
        stories_hidden: false,
        stories_hidden_min: false,
        stories_unavailable: true,
        signature_profiles: false,
        autotranslation: false,
        broadcast_messages_allowed: false,
        monoforum: false,
        forum_tabs: false,
        in_news: false,
        forum_sidebar: false,
        id: spec.id,
        access_hash: Some(spec.access_hash),
        title: spec.title.clone(),
        username: spec.username.clone(),
        photo,
        date: 1_700_000_000,
        restriction_reason: None,
        admin_rights: None,
        banned_rights: None,
        default_banned_rights: None,
        participants_count: Some(100),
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
    })
}
