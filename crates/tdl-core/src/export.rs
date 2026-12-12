use std::fmt;
use std::io::{BufReader, Read};

use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use tdl_protocol::PeerIdKind;

use crate::error::CoreError;

/// Single-pass O(1)-per-message streaming parser for Telegram Desktop `result.json`
/// and `tdln chat export` `tdln-export.json`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExportStreamParser;

impl ExportStreamParser {
    /// Streams the export JSON from `reader` and returns its chat id with the ids of its
    /// `"message"` entries (only those with a file or photo when `only_media`), without
    /// buffering the message array or allocating a `serde_json::Value` tree for `"raw"` fields.
    pub fn collect_message_ids<R: Read>(
        reader: R,
        only_media: bool,
    ) -> Result<(i64, Vec<i32>), CoreError> {
        let (id, _, ids) = Self::collect_typed_message_ids(reader, only_media)?;
        Ok((id, ids))
    }

    /// Like [`Self::collect_message_ids`] but also maps a recognized root `"type"`
    /// (Telegram Desktop `saved_messages`/`personal_chat`/`private_group`/`private_channel`/
    /// ... and `tdln chat export` `user`/`chat`/`channel`) to its [`PeerIdKind`].
    /// Untyped exports and unrecognized kinds return `None`, keeping the legacy resolution.
    /// A typed chat kind must be honored because peer-id sequences overlap between kinds.
    pub fn collect_typed_message_ids<R: Read>(
        reader: R,
        only_media: bool,
    ) -> Result<(i64, Option<PeerIdKind>, Vec<i32>), CoreError> {
        let mut de = serde_json::Deserializer::from_reader(BufReader::new(reader));
        let mut state = StreamState {
            chat_id: None,
            kind: None,
            saw_messages: false,
            only_media,
            ids: Vec::new(),
        };

        RootSeed { state: &mut state }
            .deserialize(&mut de)
            .map_err(|e| CoreError::InvalidExport(format!("failed to parse export JSON: {e}")))?;

        de.end()
            .map_err(|e| CoreError::InvalidExport(format!("trailing or truncated JSON: {e}")))?;

        let chat_id = state
            .chat_id
            .filter(|&id| id != 0)
            .ok_or_else(|| CoreError::InvalidExport("missing or zero chat id".to_string()))?;

        if !state.saw_messages {
            return Err(CoreError::InvalidExport(
                "missing 'messages' array in export JSON".to_string(),
            ));
        }

        Ok((chat_id, state.kind, state.ids))
    }
}

struct StreamState {
    chat_id: Option<i64>,
    kind: Option<PeerIdKind>,
    saw_messages: bool,
    only_media: bool,
    ids: Vec<i32>,
}

struct RootSeed<'s> {
    state: &'s mut StreamState,
}

impl<'de> DeserializeSeed<'de> for RootSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(RootVisitor { state: self.state })
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum RootFieldKey {
    Id,
    Name,
    Type,
    Messages,
    #[serde(other)]
    Ignore,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum MessageFieldKey {
    Id,
    Type,
    File,
    Photo,
    Date,
    DateUnixtime,
    #[serde(other)]
    Ignore,
}

struct RootVisitor<'s> {
    state: &'s mut StreamState,
}

impl<'de> Visitor<'de> for RootVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Telegram export JSON object")
    }

    fn visit_map<M>(self, mut map: M) -> Result<(), M::Error>
    where
        M: MapAccess<'de>,
    {
        while let Some(key) = map.next_key::<RootFieldKey>()? {
            match key {
                RootFieldKey::Id => {
                    let id = map.next_value::<Option<i64>>()?;
                    if let Some(v) = id {
                        self.state.chat_id = Some(v);
                    }
                }
                // Read but unused: a chat name that is not a string still rejects the export.
                RootFieldKey::Name => {
                    map.next_value::<Option<StrCheck<false>>>()?;
                }
                RootFieldKey::Type => {
                    self.state.kind = match map.next_value::<Option<String>>()?.as_deref() {
                        Some(
                            "saved_messages" | "replies" | "personal_chat" | "bot_chat" | "user",
                        ) => Some(PeerIdKind::User),
                        Some("private_group" | "chat") => Some(PeerIdKind::Chat),
                        Some(
                            "private_supergroup" | "public_supergroup" | "private_channel"
                            | "public_channel" | "channel",
                        ) => Some(PeerIdKind::Channel),
                        _ => None,
                    };
                }
                RootFieldKey::Messages => {
                    self.state.saw_messages = true;
                    map.next_value_seed(MessagesSeqSeed {
                        state: &mut *self.state,
                    })?;
                }
                RootFieldKey::Ignore => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

struct MessagesSeqSeed<'s> {
    state: &'s mut StreamState,
}

impl<'de> DeserializeSeed<'de> for MessagesSeqSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_seq(MessagesSeqVisitor { state: self.state })
    }
}

struct MessagesSeqVisitor<'s> {
    state: &'s mut StreamState,
}

impl<'de> Visitor<'de> for MessagesSeqVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a messages JSON array")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(maybe_msg) = seq.next_element_seed(MessageSeed)? {
            let Some(msg) = maybe_msg else {
                continue;
            };
            if self.state.only_media && !msg.has_media {
                continue;
            }
            self.state.ids.push(msg.id);
        }
        Ok(())
    }
}

struct ParsedMessage {
    id: i32,
    has_media: bool,
}

struct MessageSeed;

impl<'de> DeserializeSeed<'de> for MessageSeed {
    type Value = Option<ParsedMessage>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(MessageVisitor)
    }
}

struct MessageVisitor;

impl<'de> Visitor<'de> for MessageVisitor {
    type Value = Option<ParsedMessage>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a message JSON object or ignored non-object item")
    }

    fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        let mut id: Option<i64> = None;
        let mut is_message = false;
        let mut has_file = false;
        let mut has_photo = false;

        while let Some(key) = map.next_key::<MessageFieldKey>()? {
            match key {
                MessageFieldKey::Id => {
                    id = map.next_value::<Option<i64>>()?;
                }
                MessageFieldKey::Type => {
                    is_message = map
                        .next_value::<Option<StrCheck<true>>>()?
                        .is_some_and(|v| v.0);
                }
                MessageFieldKey::File => {
                    has_file = map
                        .next_value::<Option<StrCheck<false>>>()?
                        .is_some_and(|v| v.0);
                }
                MessageFieldKey::Photo => {
                    has_photo = map
                        .next_value::<Option<StrCheck<false>>>()?
                        .is_some_and(|v| v.0);
                }
                // Dates are not used, but a date of the wrong type still rejects the export.
                MessageFieldKey::Date => {
                    map.next_value::<Option<FlexTimestamp<true>>>()?;
                }
                MessageFieldKey::DateUnixtime => {
                    map.next_value::<Option<FlexTimestamp<false>>>()?;
                }
                MessageFieldKey::Ignore => {
                    // Zero-allocation skip for `"raw"`, `"text"`, `"text_entities"`, `"reactions"`, etc.
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }

        let Some(raw_id) = id else {
            return Ok(None);
        };
        if raw_id <= 0 {
            return Ok(None);
        }
        let Ok(msg_id) = i32::try_from(raw_id) else {
            return Ok(None);
        };
        if !is_message {
            return Ok(None);
        }

        Ok(Some(ParsedMessage {
            id: msg_id,
            has_media: has_file || has_photo,
        }))
    }

    // Match Go `if mv.ValueType != jstream.Object { continue }`
    fn visit_bool<E: de::Error>(self, _v: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

/// Validates a JSON string without allocating: when `MATCH_MESSAGE` is `true`, evaluates
/// `v == "message"`; otherwise evaluates `!v.is_empty()`.
struct StrCheck<const MATCH_MESSAGE: bool>(bool);

impl<'de, const MATCH_MESSAGE: bool> serde::Deserialize<'de> for StrCheck<MATCH_MESSAGE> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V<const MATCH_MESSAGE: bool>;
        impl<const MATCH_MESSAGE: bool> Visitor<'_> for V<MATCH_MESSAGE> {
            type Value = StrCheck<MATCH_MESSAGE>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                let matched = if MATCH_MESSAGE {
                    v == "message"
                } else {
                    !v.is_empty()
                };
                Ok(StrCheck(matched))
            }
        }
        deserializer.deserialize_str(V)
    }
}

/// Validates `"date"` (`CHECK_I64 = true`) or `"date_unixtime"` (`CHECK_I64 = false`)
/// as a string or integer without allocating or retaining the value.
struct FlexTimestamp<const CHECK_I64: bool>;

impl<'de, const CHECK_I64: bool> serde::Deserialize<'de> for FlexTimestamp<CHECK_I64> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V<const CHECK_I64: bool>;
        impl<'de, const CHECK_I64: bool> Visitor<'de> for V<CHECK_I64> {
            type Value = FlexTimestamp<CHECK_I64>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(if CHECK_I64 {
                    "unix integer timestamp or ISO date string"
                } else {
                    "unix timestamp as string or integer"
                })
            }
            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(FlexTimestamp)
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                if CHECK_I64 && i64::try_from(v).is_err() {
                    return Err(de::Error::custom("date integer overflow"));
                }
                Ok(FlexTimestamp)
            }
            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(FlexTimestamp)
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn parses_desktop_result_json_and_tdl_export_json() {
        let desktop_json = r#"{
            "name": "Test chat",
            "type": "private_group",
            "id": 12345,
            "messages": [
                {"id": 1, "type": "service", "action": "create_group", "text": ""},
                {"id": 2, "type": "message", "date": "2024-01-01T00:00:00", "date_unixtime": "1704067200", "from": "Alice", "from_id": "user1", "photo": "photos/a.jpg", "text": ["Hello ", {"type": "bold", "text": "World"}, "!"]},
                {"id": 3, "type": "message", "date": "2024-01-01T00:01:00", "date_unixtime": "1704067260", "text": "plain text"}
            ]
        }"#;

        let (chat_id, media_ids) =
            ExportStreamParser::collect_message_ids(desktop_json.as_bytes(), true).expect("media");
        assert_eq!(chat_id, 12345);
        assert_eq!(media_ids, vec![2]);

        let (_, all_ids) =
            ExportStreamParser::collect_message_ids(desktop_json.as_bytes(), false).expect("all");
        assert_eq!(all_ids, vec![2, 3]);

        // tdl-export.json with integer date and nested raw field, and messages before id
        let tdl_export = r#"{
            "messages": [
                {"id": 10, "type": "message", "file": "doc.pdf", "date": 1700000000, "text": "hi", "raw": {"ID": 10, "Flags": 999, "Nested": [1,2,3]}},
                {"id": 11, "type": "message", "file": "", "date": 1700000005, "text": "empty file"}
            ],
            "id": 987654321
        }"#;
        let (cid, ids) =
            ExportStreamParser::collect_message_ids(tdl_export.as_bytes(), true).expect("tdl");
        assert_eq!(cid, 987_654_321);
        assert_eq!(ids, vec![10]);
    }

    #[test]
    fn typed_exports_map_root_type_to_peer_kind() {
        for (ty, want) in [
            ("saved_messages", PeerIdKind::User),
            ("private_group", PeerIdKind::Chat),
            ("public_supergroup", PeerIdKind::Channel),
            ("channel", PeerIdKind::Channel),
        ] {
            // Root "type" intentionally appears after "messages".
            let payload = format!(
                r#"{{"id":5,"messages":[{{"id":1,"type":"message","file":"f.bin"}}],"type":"{ty}"}}"#
            );
            let (cid, kind, ids) =
                ExportStreamParser::collect_typed_message_ids(payload.as_bytes(), true)
                    .expect("parse");
            assert_eq!(cid, 5);
            assert_eq!(kind, Some(want), "type {ty}");
            assert_eq!(ids, vec![1]);
        }

        // Untyped and unrecognized exports keep the legacy untyped resolution.
        for payload in [
            r#"{"id":5,"messages":[{"id":1,"type":"message","file":"f.bin"}]}"#,
            r#"{"id":5,"type":"unknown_future_kind","messages":[{"id":1,"type":"message","file":"f.bin"}]}"#,
        ] {
            let (_, kind, _) =
                ExportStreamParser::collect_typed_message_ids(payload.as_bytes(), true)
                    .expect("parse");
            assert_eq!(kind, None, "{payload}");
        }
    }

    #[test]
    fn detects_truncated_and_invalid_json() {
        let truncated = r#"{"id": 123, "messages": [{"id": 1, "type": "message", "file": "a.bin""#;
        assert!(matches!(
            ExportStreamParser::collect_message_ids(truncated.as_bytes(), true),
            Err(CoreError::InvalidExport(_))
        ));

        let trailing = r#"{"id": 123, "messages": []} {"extra": 1}"#;
        assert!(matches!(
            ExportStreamParser::collect_message_ids(trailing.as_bytes(), false),
            Err(CoreError::InvalidExport(_))
        ));

        let missing_id = r#"{"messages": []}"#;
        assert!(matches!(
            ExportStreamParser::collect_message_ids(missing_id.as_bytes(), false),
            Err(CoreError::InvalidExport(_))
        ));
    }

    #[test]
    fn rejects_wrongly_typed_dates_and_chat_metadata() {
        for bad in [
            r#"{"id": 1, "messages": [{"id": 2, "type": "message", "date": true}]}"#,
            r#"{"id": 1, "messages": [{"id": 2, "type": "message", "date_unixtime": 1.5}]}"#,
            r#"{"id": 1, "messages": [{"id": 2, "type": "message", "date": 18446744073709551615}]}"#,
            r#"{"id": 1, "name": 5, "messages": []}"#,
            r#"{"id": 1, "type": ["x"], "messages": []}"#,
        ] {
            assert!(
                matches!(
                    ExportStreamParser::collect_message_ids(bad.as_bytes(), false),
                    Err(CoreError::InvalidExport(_))
                ),
                "{bad}"
            );
        }
    }

    proptest! {
        #[test]
        fn streaming_export_handles_arbitrary_order_and_raw(
            chat_id in 1i64..1_000_000_000,
            id_first in any::<bool>(),
            only_media in any::<bool>(),
            items in proptest::collection::vec((
                1i32..100_000,
                any::<bool>(), // is_message vs service
                any::<bool>(), // has_file
                any::<bool>(), // has_photo
                "[a-zA-Z0-9 ]{0,20}",
            ), 0..25),
        ) {
            let mut expected = Vec::new();
            let mut msg_jsons = Vec::new();
            for (idx, (id, is_msg, has_file, has_photo, txt)) in items.iter().enumerate() {
                let kind = if *is_msg { "message" } else { "service" };
                let file_val = if *has_file { format!("f_{idx}.bin") } else { String::new() };
                let photo_val = if *has_photo { format!("p_{idx}.jpg") } else { String::new() };
                let text_json = if idx % 2 == 0 {
                    serde_json::json!(txt)
                } else {
                    serde_json::json!([txt, {"type": "plain", "text": "!"}])
                };
                let obj = serde_json::json!({
                    "id": id,
                    "type": kind,
                    "file": file_val,
                    "photo": photo_val,
                    "date": 1700000000i64 + (idx as i64),
                    "text": text_json,
                    "raw": {"nested": {"arr": [1, 2, 3], "blob": txt}}
                });
                msg_jsons.push(obj.to_string());
                if *is_msg && (!only_media || *has_file || *has_photo) {
                    expected.push(*id);
                }
            }
            let msgs_str = msg_jsons.join(",");
            let payload = if id_first {
                format!("{{\"id\":{chat_id},\"messages\":[{msgs_str}]}}")
            } else {
                format!("{{\"messages\":[{msgs_str}],\"id\":{chat_id}}}")
            };

            let (got_cid, got_ids) =
                ExportStreamParser::collect_message_ids(payload.as_bytes(), only_media).expect("parse");
            prop_assert_eq!(got_cid, chat_id);
            prop_assert_eq!(got_ids, expected);

            // Truncated payloads must never silently succeed
            if payload.len() > 2 {
                let cut = payload.len() / 2;
                let res = ExportStreamParser::collect_message_ids(&payload.as_bytes()[..cut], only_media);
                prop_assert!(res.is_err());
            }
        }
    }

    #[test]
    fn zero_alloc_string_checks_preserve_null_duplicate_and_type_error_semantics() {
        let valid = r#"{
            "id": 42,
            "name": null,
            "type": "private_group",
            "messages": [
                {"id": 1, "type": "message", "type": null, "file": "a.bin"},
                {"id": 2, "type": "message", "file": "a.bin", "file": ""},
                {"id": 3, "type": "message", "file": null, "photo": "p.jpg"},
                {"id": 4, "type": "message", "file": "dir/f.bin", "photo": null}
            ]
        }"#;
        let (cid, ids) =
            ExportStreamParser::collect_message_ids(valid.as_bytes(), true).expect("ok");
        assert_eq!(cid, 42);
        assert_eq!(ids, vec![3, 4]);

        for bad in [
            r#"{"id": 42, "name": 123, "messages": []}"#,
            r#"{"id": 42, "messages": [{"id": 1, "type": 123}]}"#,
            r#"{"id": 42, "messages": [{"id": 1, "type": "message", "file": 123}]}"#,
            r#"{"id": 42, "messages": [{"id": 1, "type": "message", "photo": []}]}"#,
        ] {
            assert!(
                ExportStreamParser::collect_message_ids(bad.as_bytes(), true).is_err(),
                "expected invalid field type to be rejected: {bad}"
            );
        }
    }
}
