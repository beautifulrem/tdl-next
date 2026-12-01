use std::fmt;
use std::io::{BufReader, Read};

use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};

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
        let mut de = serde_json::Deserializer::from_reader(BufReader::new(reader));
        let mut state = StreamState {
            chat_id: None,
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

        Ok((chat_id, state.ids))
    }
}

struct StreamState {
    chat_id: Option<i64>,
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

enum RootFieldKey {
    Id,
    Name,
    Type,
    Messages,
    Ignore,
}

impl<'de> serde::Deserialize<'de> for RootFieldKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct KeyVisitor;
        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = RootFieldKey;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("root export JSON field name")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(match v {
                    "id" => RootFieldKey::Id,
                    "name" => RootFieldKey::Name,
                    "type" => RootFieldKey::Type,
                    "messages" => RootFieldKey::Messages,
                    _ => RootFieldKey::Ignore,
                })
            }
        }
        deserializer.deserialize_identifier(KeyVisitor)
    }
}

enum MessageFieldKey {
    Id,
    Type,
    File,
    Photo,
    Date,
    DateUnixtime,
    Ignore,
}

impl<'de> serde::Deserialize<'de> for MessageFieldKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct KeyVisitor;
        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = MessageFieldKey;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("message export JSON field name")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(match v {
                    "id" => MessageFieldKey::Id,
                    "type" => MessageFieldKey::Type,
                    "file" => MessageFieldKey::File,
                    "photo" => MessageFieldKey::Photo,
                    "date" => MessageFieldKey::Date,
                    "date_unixtime" => MessageFieldKey::DateUnixtime,
                    _ => MessageFieldKey::Ignore,
                })
            }
        }
        deserializer.deserialize_identifier(KeyVisitor)
    }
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
                // Read but unused: a chat name or type that is not a string still rejects the export.
                RootFieldKey::Name | RootFieldKey::Type => {
                    map.next_value::<Option<String>>()?;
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
        let mut msg_type: Option<String> = None;
        let mut file: Option<String> = None;
        let mut photo: Option<String> = None;

        while let Some(key) = map.next_key::<MessageFieldKey>()? {
            match key {
                MessageFieldKey::Id => {
                    id = map.next_value::<Option<i64>>()?;
                }
                MessageFieldKey::Type => {
                    msg_type = map.next_value::<Option<String>>()?;
                }
                MessageFieldKey::File => {
                    file = map.next_value::<Option<String>>()?;
                }
                MessageFieldKey::Photo => {
                    photo = map.next_value::<Option<String>>()?;
                }
                // Dates are not used, but a date of the wrong type still rejects the export.
                MessageFieldKey::Date => {
                    map.next_value::<Option<FlexDate>>()?;
                }
                MessageFieldKey::DateUnixtime => {
                    map.next_value::<Option<FlexUnixTime>>()?;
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
        if msg_type.as_deref() != Some("message") {
            return Ok(None);
        }

        let has_file = file.as_deref().is_some_and(|s| !s.is_empty());
        let has_photo = photo.as_deref().is_some_and(|s| !s.is_empty());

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

/// `"date"` as a unix integer or an ISO string; the value itself is discarded.
struct FlexDate;

impl<'de> serde::Deserialize<'de> for FlexDate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct FlexDateVisitor;
        impl<'de> Visitor<'de> for FlexDateVisitor {
            type Value = FlexDate;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("unix integer timestamp or ISO date string")
            }
            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(FlexDate)
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                i64::try_from(v)
                    .map(|_| FlexDate)
                    .map_err(|_| de::Error::custom("date integer overflow"))
            }
            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(FlexDate)
            }
        }
        deserializer.deserialize_any(FlexDateVisitor)
    }
}

/// `"date_unixtime"` as a string or an integer; the value itself is discarded.
struct FlexUnixTime;

impl<'de> serde::Deserialize<'de> for FlexUnixTime {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = FlexUnixTime;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("unix timestamp as string or integer")
            }
            fn visit_i64<E: de::Error>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(FlexUnixTime)
            }
            fn visit_u64<E: de::Error>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(FlexUnixTime)
            }
            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(FlexUnixTime)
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
}
