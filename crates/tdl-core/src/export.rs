use std::fmt;
use std::io::{BufReader, Read};

use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};

use crate::error::CoreError;

/// Options controlling streaming JSON export parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExportParseOptions {
    pub only_media: bool,
    pub include_content: bool,
}

/// Metadata extracted for a single filtered message from `result.json` or `tdln-export.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedMessageMeta {
    pub id: i32,
    pub date_unixtime: Option<i64>,
    pub file: Option<String>,
    pub photo: Option<String>,
    pub from: Option<String>,
    pub from_id: Option<String>,
    pub text: Option<String>,
}

/// Summary returned after streaming an entire export JSON file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportStreamSummary {
    pub chat_id: i64,
    pub chat_name: Option<String>,
    pub chat_type: Option<String>,
    pub total_seen: usize,
    pub total_matched: usize,
}

/// Single-pass O(1)-per-message streaming parser for Telegram Desktop `result.json`
/// and `tdln chat export` `tdln-export.json`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExportStreamParser;

impl ExportStreamParser {
    /// Streams JSON from `reader`, invoking `on_message` for each matching message without
    /// buffering the message array or allocating a `serde_json::Value` tree for `"raw"` fields.
    pub fn parse_reader<R, F>(
        reader: R,
        opts: ExportParseOptions,
        mut on_message: F,
    ) -> Result<ExportStreamSummary, CoreError>
    where
        R: Read,
        F: FnMut(ExportedMessageMeta) -> Result<(), CoreError>,
    {
        let buf = BufReader::new(reader);
        let mut de = serde_json::Deserializer::from_reader(buf);

        let mut state = StreamState {
            chat_id: None,
            chat_name: None,
            chat_type: None,
            saw_messages: false,
            total_seen: 0,
            total_matched: 0,
            opts,
            on_message: &mut on_message,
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

        Ok(ExportStreamSummary {
            chat_id,
            chat_name: state.chat_name,
            chat_type: state.chat_type,
            total_seen: state.total_seen,
            total_matched: state.total_matched,
        })
    }

    /// Convenience helper that streams the JSON export and collects only `(chat_id, Vec<i32>)`.
    pub fn collect_message_ids<R: Read>(
        reader: R,
        only_media: bool,
    ) -> Result<(i64, Vec<i32>), CoreError> {
        let mut ids = Vec::new();
        let summary = Self::parse_reader(
            reader,
            ExportParseOptions {
                only_media,
                include_content: false,
            },
            |msg| {
                ids.push(msg.id);
                Ok(())
            },
        )?;
        Ok((summary.chat_id, ids))
    }
}

struct StreamState<'cb, F> {
    chat_id: Option<i64>,
    chat_name: Option<String>,
    chat_type: Option<String>,
    saw_messages: bool,
    total_seen: usize,
    total_matched: usize,
    opts: ExportParseOptions,
    on_message: &'cb mut F,
}

struct RootSeed<'s, 'cb, F> {
    state: &'s mut StreamState<'cb, F>,
}

impl<'de, 's, 'cb, F> DeserializeSeed<'de> for RootSeed<'s, 'cb, F>
where
    F: FnMut(ExportedMessageMeta) -> Result<(), CoreError>,
{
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
    From,
    FromId,
    Text,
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
                    "from" => MessageFieldKey::From,
                    "from_id" => MessageFieldKey::FromId,
                    "text" => MessageFieldKey::Text,
                    _ => MessageFieldKey::Ignore,
                })
            }
        }
        deserializer.deserialize_identifier(KeyVisitor)
    }
}

struct RootVisitor<'s, 'cb, F> {
    state: &'s mut StreamState<'cb, F>,
}

impl<'de, 's, 'cb, F> Visitor<'de> for RootVisitor<'s, 'cb, F>
where
    F: FnMut(ExportedMessageMeta) -> Result<(), CoreError>,
{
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
                RootFieldKey::Name => {
                    self.state.chat_name = map.next_value::<Option<String>>()?;
                }
                RootFieldKey::Type => {
                    self.state.chat_type = map.next_value::<Option<String>>()?;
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

struct MessagesSeqSeed<'s, 'cb, F> {
    state: &'s mut StreamState<'cb, F>,
}

impl<'de, 's, 'cb, F> DeserializeSeed<'de> for MessagesSeqSeed<'s, 'cb, F>
where
    F: FnMut(ExportedMessageMeta) -> Result<(), CoreError>,
{
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_seq(MessagesSeqVisitor { state: self.state })
    }
}

struct MessagesSeqVisitor<'s, 'cb, F> {
    state: &'s mut StreamState<'cb, F>,
}

impl<'de, 's, 'cb, F> Visitor<'de> for MessagesSeqVisitor<'s, 'cb, F>
where
    F: FnMut(ExportedMessageMeta) -> Result<(), CoreError>,
{
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a messages JSON array")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        while let Some(maybe_msg) = seq.next_element_seed(MessageSeed {
            include_content: self.state.opts.include_content,
        })? {
            self.state.total_seen += 1;
            let Some(msg) = maybe_msg else {
                continue;
            };
            if self.state.opts.only_media && !msg.has_media {
                continue;
            }
            self.state.total_matched += 1;
            (self.state.on_message)(msg.meta).map_err(de::Error::custom)?;
        }
        Ok(())
    }
}

struct ParsedMessageCandidate {
    meta: ExportedMessageMeta,
    has_media: bool,
}

struct MessageSeed {
    include_content: bool,
}

impl<'de> DeserializeSeed<'de> for MessageSeed {
    type Value = Option<ParsedMessageCandidate>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(MessageVisitor {
            include_content: self.include_content,
        })
    }
}

struct MessageVisitor {
    include_content: bool,
}

impl<'de> Visitor<'de> for MessageVisitor {
    type Value = Option<ParsedMessageCandidate>;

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
        let mut date_int: Option<i64> = None;
        let mut date_unixtime: Option<i64> = None;
        let mut from: Option<String> = None;
        let mut from_id: Option<String> = None;
        let mut text: Option<String> = None;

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
                MessageFieldKey::Date => {
                    if let Some(FlexDate::Unix(ts)) = map.next_value::<Option<FlexDate>>()? {
                        date_int = Some(ts);
                    }
                }
                MessageFieldKey::DateUnixtime => {
                    date_unixtime = map.next_value::<Option<FlexUnixTime>>()?.and_then(|v| v.0);
                }
                MessageFieldKey::From if self.include_content => {
                    from = map.next_value::<Option<String>>()?;
                }
                MessageFieldKey::FromId if self.include_content => {
                    from_id = map.next_value::<Option<String>>()?;
                }
                MessageFieldKey::Text if self.include_content => {
                    text = map.next_value::<Option<FlexText>>()?.map(|t| t.0);
                }
                MessageFieldKey::From
                | MessageFieldKey::FromId
                | MessageFieldKey::Text
                | MessageFieldKey::Ignore => {
                    // Zero-allocation skip for `"raw"`, `"text_entities"`, `"reactions"`, etc.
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

        Ok(Some(ParsedMessageCandidate {
            meta: ExportedMessageMeta {
                id: msg_id,
                date_unixtime: date_unixtime.or(date_int),
                file: file.filter(|s| !s.is_empty()),
                photo: photo.filter(|s| !s.is_empty()),
                from,
                from_id,
                text,
            },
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

enum FlexDate {
    Unix(i64),
    IsoString,
}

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
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(FlexDate::Unix(v))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                i64::try_from(v)
                    .map(FlexDate::Unix)
                    .map_err(|_| de::Error::custom("date integer overflow"))
            }
            fn visit_str<E: de::Error>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(FlexDate::IsoString)
            }
        }
        deserializer.deserialize_any(FlexDateVisitor)
    }
}

struct FlexUnixTime(Option<i64>);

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
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(FlexUnixTime(Some(v)))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(FlexUnixTime(i64::try_from(v).ok()))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(FlexUnixTime(v.trim().parse::<i64>().ok()))
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct FlexText(String);

impl<'de> serde::Deserialize<'de> for FlexText {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = FlexText;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("string or Telegram Desktop text entity array")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(FlexText(v.to_string()))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(FlexText(v))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = String::new();
                while let Some(part) = seq.next_element::<TextEntityPart>()? {
                    out.push_str(&part.0);
                }
                Ok(FlexText(out))
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct TextEntityPart(String);

impl<'de> serde::Deserialize<'de> for TextEntityPart {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = TextEntityPart;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("string or {text: ...} entity object")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(TextEntityPart(v.to_string()))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(TextEntityPart(v))
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut text = String::new();
                while let Some(k) = map.next_key::<String>()? {
                    if k == "text" {
                        if let Some(v) = map.next_value::<Option<String>>()? {
                            text = v;
                        }
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(TextEntityPart(text))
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

        let mut captured = Vec::new();
        let summary = ExportStreamParser::parse_reader(
            desktop_json.as_bytes(),
            ExportParseOptions {
                only_media: false,
                include_content: true,
            },
            |m| {
                captured.push(m);
                Ok(())
            },
        )
        .expect("all");
        assert_eq!(summary.total_seen, 3);
        assert_eq!(summary.total_matched, 2);
        assert_eq!(captured[0].text.as_deref(), Some("Hello World!"));
        assert_eq!(captured[0].date_unixtime, Some(1_704_067_200));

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
