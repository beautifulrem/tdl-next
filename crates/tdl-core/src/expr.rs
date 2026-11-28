use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use base64::Engine as _;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use regex::Regex;

use crate::error::CoreError;

/// Dynamic value model for Go `github.com/expr-lang/expr v1.17.8` compatibility.
#[derive(Debug, Clone, PartialEq)]
pub enum ExprValue {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Bytes(Vec<u8>),
    Array(Vec<ExprValue>),
    Map(BTreeMap<String, ExprValue>),
    DateTime(i64),
    Duration(i64),
}

impl ExprValue {
    /// Returns the `expr` runtime type name (`type(x)`).
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Nil => "nil",
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Float(_) => "float64",
            Self::String(_) => "string",
            Self::Bytes(_) => "[]byte",
            Self::Array(_) => "[]interface {}",
            Self::Map(_) => "map[string]interface {}",
            Self::DateTime(_) => "time.Time",
            Self::Duration(_) => "time.Duration",
        }
    }

    pub fn is_nil(&self) -> bool {
        matches!(self, Self::Nil)
    }

    pub fn as_bool(&self) -> Result<bool, CoreError> {
        match self {
            Self::Bool(b) => Ok(*b),
            other => Err(CoreError::ExprError(format!(
                "expected bool, got {}",
                other.type_name()
            ))),
        }
    }

    pub fn as_str(&self) -> Result<&str, CoreError> {
        match self {
            Self::String(s) => Ok(s),
            other => Err(CoreError::ExprError(format!(
                "expected string, got {}",
                other.type_name()
            ))),
        }
    }

    pub fn as_i64(&self) -> Result<i64, CoreError> {
        match self {
            Self::Int(i) => Ok(*i),
            Self::Float(f) => Ok(*f as i64),
            other => Err(CoreError::ExprError(format!(
                "expected int, got {}",
                other.type_name()
            ))),
        }
    }

    pub fn as_f64(&self) -> Result<f64, CoreError> {
        match self {
            Self::Float(f) => Ok(*f),
            Self::Int(i) => Ok(*i as f64),
            other => Err(CoreError::ExprError(format!(
                "expected float, got {}",
                other.type_name()
            ))),
        }
    }
}

/// Destination returned by `up --to` and `forward --to` expressions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteTarget {
    pub peer: String,
    pub thread: Option<i32>,
}

/// Environment schema for `chat ls -f`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatTopic {
    pub id: i32,
    pub title: String,
}

impl ChatTopic {
    pub fn to_expr_value(&self) -> ExprValue {
        ExprValue::Map(BTreeMap::from([
            ("ID".into(), ExprValue::Int(i64::from(self.id))),
            ("Title".into(), ExprValue::String(self.title.clone())),
        ]))
    }
}

/// Environment struct matching Go `app/chat/ls.go`'s `Dialog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatDialog {
    pub id: i64,
    pub dialog_type: String,
    pub visible_name: String,
    pub username: String,
    pub topics: Vec<ChatTopic>,
}

impl ChatDialog {
    pub fn to_expr_value(&self) -> ExprValue {
        ExprValue::Map(BTreeMap::from([
            ("ID".into(), ExprValue::Int(self.id)),
            ("Type".into(), ExprValue::String(self.dialog_type.clone())),
            (
                "VisibleName".into(),
                ExprValue::String(self.visible_name.clone()),
            ),
            ("Username".into(), ExprValue::String(self.username.clone())),
            (
                "Topics".into(),
                ExprValue::Array(self.topics.iter().map(ChatTopic::to_expr_value).collect()),
            ),
        ]))
    }
}

/// Environment struct matching Go `pkg/texpr/env.go`'s `EnvMessageMedia`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnvMessageMedia {
    pub name: String,
    pub size: i64,
    pub dc: i32,
}

impl EnvMessageMedia {
    pub fn to_expr_value(&self) -> ExprValue {
        ExprValue::Map(BTreeMap::from([
            ("Name".into(), ExprValue::String(self.name.clone())),
            ("Size".into(), ExprValue::Int(self.size)),
            ("DC".into(), ExprValue::Int(i64::from(self.dc))),
        ]))
    }
}

/// Environment struct matching Go `pkg/texpr/env.go`'s `EnvMessage`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnvMessage {
    pub mentioned: bool,
    pub silent: bool,
    pub from_scheduled: bool,
    pub pinned: bool,
    pub id: i32,
    pub from_id: i64,
    pub date: i32,
    pub message: String,
    pub media: EnvMessageMedia,
    pub views: i32,
    pub forwards: i32,
}

impl EnvMessage {
    pub fn to_expr_value(&self) -> ExprValue {
        ExprValue::Map(BTreeMap::from([
            ("Mentioned".into(), ExprValue::Bool(self.mentioned)),
            ("Silent".into(), ExprValue::Bool(self.silent)),
            ("FromScheduled".into(), ExprValue::Bool(self.from_scheduled)),
            ("Pinned".into(), ExprValue::Bool(self.pinned)),
            ("ID".into(), ExprValue::Int(i64::from(self.id))),
            ("FromID".into(), ExprValue::Int(self.from_id)),
            ("Date".into(), ExprValue::Int(i64::from(self.date))),
            ("Message".into(), ExprValue::String(self.message.clone())),
            ("Media".into(), self.media.to_expr_value()),
            ("Views".into(), ExprValue::Int(i64::from(self.views))),
            ("Forwards".into(), ExprValue::Int(i64::from(self.forwards))),
        ]))
    }
}

/// Environment struct matching Go `app/up/up.go`'s `Env`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UploadEnv {
    pub file_path: String,
    pub file_name: String,
    pub file_ext: String,
    pub thumb_path: String,
    pub mime: String,
}

impl UploadEnv {
    pub fn to_expr_value(&self) -> ExprValue {
        ExprValue::Map(BTreeMap::from([
            ("FilePath".into(), ExprValue::String(self.file_path.clone())),
            ("FileName".into(), ExprValue::String(self.file_name.clone())),
            ("FileExt".into(), ExprValue::String(self.file_ext.clone())),
            (
                "ThumbPath".into(),
                ExprValue::String(self.thumb_path.clone()),
            ),
            ("MIME".into(), ExprValue::String(self.mime.clone())),
        ]))
    }
}

/// `From` sub-struct in Go `app/forward/iter.go`'s `env`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ForwardFrom {
    pub id: i64,
    pub username: String,
    pub visible_name: String,
}

impl ForwardFrom {
    pub fn to_expr_value(&self) -> ExprValue {
        ExprValue::Map(BTreeMap::from([
            ("ID".into(), ExprValue::Int(self.id)),
            ("Username".into(), ExprValue::String(self.username.clone())),
            (
                "VisibleName".into(),
                ExprValue::String(self.visible_name.clone()),
            ),
        ]))
    }
}

/// Environment struct matching Go `app/forward/iter.go`'s `env`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ForwardEnv {
    pub from: ForwardFrom,
    pub message: EnvMessage,
}

impl ForwardEnv {
    pub fn to_expr_value(&self) -> ExprValue {
        ExprValue::Map(BTreeMap::from([
            ("From".into(), self.from.to_expr_value()),
            ("Message".into(), self.message.to_expr_value()),
        ]))
    }
}

/// Borrowed evaluation environment avoiding intermediate `BTreeMap` / `String` allocations
/// when evaluating expressions against typed domain structs (`EnvMessage`, `ChatDialog`, etc.).
pub trait ExprEnv {
    /// Resolves a top-level identifier from the environment (returning `None` if absent).
    fn resolve_ident(&self, name: &str) -> Option<ExprValue>;

    /// Fast-path two-segment member access (`root.field`) without materializing intermediate maps.
    /// Returns `Some(val)` if handled directly, or `None` to fall back to `resolve_ident(root)`.
    fn resolve_member(&self, root: &str, field: &str) -> Option<ExprValue> {
        let _ = (root, field);
        None
    }
}

impl ExprEnv for ExprValue {
    fn resolve_ident(&self, name: &str) -> Option<ExprValue> {
        if let Self::Map(m) = self {
            m.get(name).cloned()
        } else {
            None
        }
    }

    fn resolve_member(&self, root: &str, field: &str) -> Option<ExprValue> {
        let Self::Map(m) = self else {
            return None;
        };
        let obj = m.get(root)?;
        match obj {
            Self::Map(inner) => Some(inner.get(field).cloned().unwrap_or(Self::Nil)),
            _ => None,
        }
    }
}

impl ExprEnv for ChatDialog {
    fn resolve_ident(&self, name: &str) -> Option<ExprValue> {
        match name {
            "ID" => Some(ExprValue::Int(self.id)),
            "Type" => Some(ExprValue::String(self.dialog_type.clone())),
            "VisibleName" => Some(ExprValue::String(self.visible_name.clone())),
            "Username" => Some(ExprValue::String(self.username.clone())),
            "Topics" => Some(ExprValue::Array(
                self.topics.iter().map(ChatTopic::to_expr_value).collect(),
            )),
            _ => None,
        }
    }
}

impl ExprEnv for EnvMessage {
    fn resolve_ident(&self, name: &str) -> Option<ExprValue> {
        match name {
            "Mentioned" => Some(ExprValue::Bool(self.mentioned)),
            "Silent" => Some(ExprValue::Bool(self.silent)),
            "FromScheduled" => Some(ExprValue::Bool(self.from_scheduled)),
            "Pinned" => Some(ExprValue::Bool(self.pinned)),
            "ID" => Some(ExprValue::Int(i64::from(self.id))),
            "FromID" => Some(ExprValue::Int(self.from_id)),
            "Date" => Some(ExprValue::Int(i64::from(self.date))),
            "Message" => Some(ExprValue::String(self.message.clone())),
            "Media" => Some(self.media.to_expr_value()),
            "Views" => Some(ExprValue::Int(i64::from(self.views))),
            "Forwards" => Some(ExprValue::Int(i64::from(self.forwards))),
            _ => None,
        }
    }

    fn resolve_member(&self, root: &str, field: &str) -> Option<ExprValue> {
        if root != "Media" {
            return None;
        }
        Some(match field {
            "Name" => ExprValue::String(self.media.name.clone()),
            "Size" => ExprValue::Int(self.media.size),
            "DC" => ExprValue::Int(i64::from(self.media.dc)),
            _ => ExprValue::Nil,
        })
    }
}

impl ExprEnv for UploadEnv {
    fn resolve_ident(&self, name: &str) -> Option<ExprValue> {
        match name {
            "FilePath" => Some(ExprValue::String(self.file_path.clone())),
            "FileName" => Some(ExprValue::String(self.file_name.clone())),
            "FileExt" => Some(ExprValue::String(self.file_ext.clone())),
            "ThumbPath" => Some(ExprValue::String(self.thumb_path.clone())),
            "MIME" => Some(ExprValue::String(self.mime.clone())),
            _ => None,
        }
    }
}

impl ExprEnv for ForwardEnv {
    fn resolve_ident(&self, name: &str) -> Option<ExprValue> {
        match name {
            "From" => Some(self.from.to_expr_value()),
            "Message" => Some(self.message.to_expr_value()),
            _ => None,
        }
    }

    fn resolve_member(&self, root: &str, field: &str) -> Option<ExprValue> {
        match root {
            "From" => Some(match field {
                "ID" => ExprValue::Int(self.from.id),
                "Username" => ExprValue::String(self.from.username.clone()),
                "VisibleName" => ExprValue::String(self.from.visible_name.clone()),
                _ => ExprValue::Nil,
            }),
            "Message" => Some(self.message.resolve_ident(field).unwrap_or(ExprValue::Nil)),
            _ => None,
        }
    }
}

/// Available typed environments for `-` field introspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExprEnvKind {
    ChatDialog,
    EnvMessage,
    UploadEnv,
    ForwardEnv,
}

/// Single leaf entry produced by [`FieldsIntrospector`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldEntry {
    pub path: String,
    pub go_type: String,
    pub comment: String,
}

/// Recursive schema descriptor mirroring Go `pkg/texpr/fields.go`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldSchemaNode {
    Leaf {
        go_type: &'static str,
        comment: &'static str,
    },
    Struct(Vec<(&'static str, FieldSchemaNode)>),
    Slice(Box<FieldSchemaNode>),
}

/// Introspects typed `tdl` environments for the `-` CLI flag (`pkg/texpr/fields.go`).
#[derive(Debug, Clone, Copy, Default)]
pub struct FieldsIntrospector;

impl FieldsIntrospector {
    /// Returns leaf field entries for a built-in `tdl` environment kind.
    pub fn fields_for(kind: ExprEnvKind) -> Vec<FieldEntry> {
        let schema = match kind {
            ExprEnvKind::ChatDialog => FieldSchemaNode::Struct(vec![
                (
                    "ID",
                    FieldSchemaNode::Leaf {
                        go_type: "int64",
                        comment: "ID of dialog",
                    },
                ),
                (
                    "Type",
                    FieldSchemaNode::Leaf {
                        go_type: "string",
                        comment: "Type of dialog. Can be 'private', 'channel' or 'group'",
                    },
                ),
                (
                    "VisibleName",
                    FieldSchemaNode::Leaf {
                        go_type: "string",
                        comment: "Title of channel and group, first and last name of user. If empty, output '-'",
                    },
                ),
                (
                    "Username",
                    FieldSchemaNode::Leaf {
                        go_type: "string",
                        comment: "Username of dialog. If empty, output '-'",
                    },
                ),
                (
                    "Topics",
                    FieldSchemaNode::Slice(Box::new(FieldSchemaNode::Struct(vec![
                        (
                            "ID",
                            FieldSchemaNode::Leaf {
                                go_type: "int",
                                comment: "ID of topic",
                            },
                        ),
                        (
                            "Title",
                            FieldSchemaNode::Leaf {
                                go_type: "string",
                                comment: "Title of topic",
                            },
                        ),
                    ]))),
                ),
            ]),
            ExprEnvKind::EnvMessage => Self::env_message_schema(),
            ExprEnvKind::UploadEnv => FieldSchemaNode::Struct(vec![
                (
                    "FilePath",
                    FieldSchemaNode::Leaf {
                        go_type: "string",
                        comment: "File path",
                    },
                ),
                (
                    "FileName",
                    FieldSchemaNode::Leaf {
                        go_type: "string",
                        comment: "File name",
                    },
                ),
                (
                    "FileExt",
                    FieldSchemaNode::Leaf {
                        go_type: "string",
                        comment: "File extension",
                    },
                ),
                (
                    "ThumbPath",
                    FieldSchemaNode::Leaf {
                        go_type: "string",
                        comment: "Thumbnail path",
                    },
                ),
                (
                    "MIME",
                    FieldSchemaNode::Leaf {
                        go_type: "string",
                        comment: "File mime type",
                    },
                ),
            ]),
            ExprEnvKind::ForwardEnv => FieldSchemaNode::Struct(vec![
                (
                    "From",
                    FieldSchemaNode::Struct(vec![
                        (
                            "ID",
                            FieldSchemaNode::Leaf {
                                go_type: "int64",
                                comment: "ID of dialog",
                            },
                        ),
                        (
                            "Username",
                            FieldSchemaNode::Leaf {
                                go_type: "string",
                                comment: "Username of dialog",
                            },
                        ),
                        (
                            "VisibleName",
                            FieldSchemaNode::Leaf {
                                go_type: "string",
                                comment: "Title of channel and group, first and last name of user",
                            },
                        ),
                    ]),
                ),
                ("Message", Self::env_message_schema()),
            ]),
        };
        Self::walk_schema(&schema)
    }

    fn env_message_schema() -> FieldSchemaNode {
        FieldSchemaNode::Struct(vec![
            (
                "Mentioned",
                FieldSchemaNode::Leaf {
                    go_type: "bool",
                    comment: "Whether we were mentioned in this message",
                },
            ),
            (
                "Silent",
                FieldSchemaNode::Leaf {
                    go_type: "bool",
                    comment: "Whether this is a silent message (no notification triggered)",
                },
            ),
            (
                "FromScheduled",
                FieldSchemaNode::Leaf {
                    go_type: "bool",
                    comment: "Whether this is a scheduled message",
                },
            ),
            (
                "Pinned",
                FieldSchemaNode::Leaf {
                    go_type: "bool",
                    comment: "Whether this message is pinned",
                },
            ),
            (
                "ID",
                FieldSchemaNode::Leaf {
                    go_type: "int",
                    comment: "ID of the message",
                },
            ),
            (
                "FromID",
                FieldSchemaNode::Leaf {
                    go_type: "int64",
                    comment: "ID of the sender of the message",
                },
            ),
            (
                "Date",
                FieldSchemaNode::Leaf {
                    go_type: "int",
                    comment: "Date of the message",
                },
            ),
            (
                "Message",
                FieldSchemaNode::Leaf {
                    go_type: "string",
                    comment: "The message",
                },
            ),
            (
                "Media",
                FieldSchemaNode::Struct(vec![
                    (
                        "Name",
                        FieldSchemaNode::Leaf {
                            go_type: "string",
                            comment: "File name",
                        },
                    ),
                    (
                        "Size",
                        FieldSchemaNode::Leaf {
                            go_type: "int64",
                            comment: "File size. Unit: Byte",
                        },
                    ),
                    (
                        "DC",
                        FieldSchemaNode::Leaf {
                            go_type: "int",
                            comment: "DC ID",
                        },
                    ),
                ]),
            ),
            (
                "Views",
                FieldSchemaNode::Leaf {
                    go_type: "int",
                    comment: "View count",
                },
            ),
            (
                "Forwards",
                FieldSchemaNode::Leaf {
                    go_type: "int",
                    comment: "Forward count",
                },
            ),
        ])
    }

    /// Walks an arbitrary [`FieldSchemaNode`] into dotted entries matching `pkg/texpr/fields.go`.
    pub fn walk_schema(node: &FieldSchemaNode) -> Vec<FieldEntry> {
        let mut out = Vec::new();
        let mut path = Vec::new();
        walk_schema_rec(node, &mut path, "", &mut out);
        out
    }

    /// Formats field entries as `<dotted.path>: <type> # <comment>\n` (matching `Sprint(..., false)`).
    pub fn format_fields(entries: &[FieldEntry]) -> String {
        let mut out = String::new();
        for e in entries {
            use std::fmt::Write as _;
            let _ = writeln!(out, "{}: {} # {}", e.path, e.go_type, e.comment);
        }
        out
    }
}

fn walk_schema_rec(
    node: &FieldSchemaNode,
    path: &mut Vec<String>,
    pending_comment: &str,
    out: &mut Vec<FieldEntry>,
) {
    match node {
        FieldSchemaNode::Leaf { go_type, comment } => {
            let final_comment = if comment.is_empty() {
                pending_comment
            } else {
                *comment
            };
            out.push(FieldEntry {
                path: path.join("."),
                go_type: (*go_type).to_string(),
                comment: final_comment.to_string(),
            });
        }
        FieldSchemaNode::Struct(fields) => {
            for (name, child) in fields {
                path.push((*name).to_string());
                walk_schema_rec(child, path, "", out);
                path.pop();
            }
        }
        FieldSchemaNode::Slice(elem) => {
            if let Some(last) = path.last_mut() {
                last.push_str("[]");
            }
            walk_schema_rec(elem, path, pending_comment, out);
        }
    }
}

/// Resolution mode for `--to`, `--caption`, and `--edit` inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExprInputMode {
    /// `resolveDest`: empty -> `""`, file -> contents, peer -> quoted peer, else expr.
    Destination,
    /// `resolveCaption`: empty -> `""`, file -> contents, else expr.
    Caption,
    /// `resolveEdit`: empty -> `None` (no edit), file -> contents, else expr.
    Edit,
}

/// Resolves an input flag string into an expression string following Go `app/up` & `app/forward` rules.
pub fn resolve_expr_input<F>(
    input: &str,
    mode: ExprInputMode,
    is_peer: F,
) -> Result<Option<String>, CoreError>
where
    F: Fn(&str) -> bool,
{
    if input.is_empty() {
        return Ok(match mode {
            ExprInputMode::Edit => None,
            ExprInputMode::Destination | ExprInputMode::Caption => Some(r#""""#.to_string()),
        });
    }

    if Path::new(input).is_file()
        && let Ok(contents) = fs::read_to_string(input)
    {
        return Ok(Some(contents));
    }

    if mode == ExprInputMode::Destination && is_peer(input) {
        let escaped = serde_json::to_string(input)
            .map_err(|e| CoreError::ExprError(format!("failed to quote peer '{input}': {e}")))?;
        return Ok(Some(escaped));
    }

    Ok(Some(input.to_string()))
}

const MAX_EXPR_DEPTH: usize = 64;

/// Compiled `expr` program.
#[derive(Debug, Clone)]
pub struct CompiledExpr {
    ast: ExprNode,
}

/// Clean-room Go `github.com/expr-lang/expr v1.17.8` parser and evaluator.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExprEvaluator;

impl ExprEvaluator {
    /// Compiles an `expr` source string into a reusable [`CompiledExpr`].
    pub fn compile(source: &str) -> Result<CompiledExpr, CoreError> {
        let tokens = lex_expr(source)?;
        let mut parser = ExprParser {
            tokens: &tokens,
            pos: 0,
            depth: 0,
        };
        let ast = parser.parse_expr(0)?;
        if parser.pos < parser.tokens.len() {
            return Err(CoreError::ExprError(format!(
                "unexpected trailing token {:?}",
                parser.tokens[parser.pos]
            )));
        }
        Ok(CompiledExpr { ast })
    }

    /// Compiles and evaluates `source` against `env`.
    pub fn eval(source: &str, env: &ExprValue) -> Result<ExprValue, CoreError> {
        let prog = Self::compile(source)?;
        prog.eval(env)
    }

    /// Evaluates `source` expecting a boolean result (`chat ls`, `chat export`).
    pub fn eval_bool(source: &str, env: &ExprValue) -> Result<bool, CoreError> {
        Self::eval(source, env)?.as_bool()
    }

    /// Evaluates `source` expecting a string result (`up --caption`, `forward --edit`).
    pub fn eval_string(source: &str, env: &ExprValue) -> Result<String, CoreError> {
        match Self::eval(source, env)? {
            ExprValue::String(s) => Ok(s),
            other => Err(CoreError::ExprError(format!(
                "expected string result, got {}",
                other.type_name()
            ))),
        }
    }

    /// Evaluates `source` expecting a string peer or `{ Peer, Thread }` map with WeakDecode semantics.
    pub fn eval_route_target(source: &str, env: &ExprValue) -> Result<RouteTarget, CoreError> {
        let val = Self::eval(source, env)?;
        decode_route_target(&val)
    }
}

impl CompiledExpr {
    /// Evaluates the compiled AST against `env`.
    pub fn eval(&self, env: &ExprValue) -> Result<ExprValue, CoreError> {
        self.eval_env(env)
    }

    /// Evaluates the compiled AST against any [`ExprEnv`] without intermediate map allocation.
    pub fn eval_env(&self, env: &dyn ExprEnv) -> Result<ExprValue, CoreError> {
        let mut scopes = Vec::new();
        eval_node(&self.ast, env, &mut scopes, None, 0)
    }

    pub fn eval_bool(&self, env: &ExprValue) -> Result<bool, CoreError> {
        self.eval_bool_env(env)
    }

    pub fn eval_bool_env(&self, env: &dyn ExprEnv) -> Result<bool, CoreError> {
        self.eval_env(env)?.as_bool()
    }

    pub fn eval_string(&self, env: &ExprValue) -> Result<String, CoreError> {
        self.eval_string_env(env)
    }

    pub fn eval_string_env(&self, env: &dyn ExprEnv) -> Result<String, CoreError> {
        match self.eval_env(env)? {
            ExprValue::String(s) => Ok(s),
            other => Err(CoreError::ExprError(format!(
                "expected string result, got {}",
                other.type_name()
            ))),
        }
    }

    pub fn eval_route_target(&self, env: &ExprValue) -> Result<RouteTarget, CoreError> {
        self.eval_route_target_env(env)
    }

    pub fn eval_route_target_env(&self, env: &dyn ExprEnv) -> Result<RouteTarget, CoreError> {
        let val = self.eval_env(env)?;
        decode_route_target(&val)
    }
}

/// Case-insensitive `mapstructure.WeakDecode` into `RouteTarget { peer, thread }`.
pub fn decode_route_target(val: &ExprValue) -> Result<RouteTarget, CoreError> {
    match val {
        ExprValue::String(s) => Ok(RouteTarget {
            peer: s.clone(),
            thread: None,
        }),
        ExprValue::Map(map) => {
            let mut peer: Option<String> = None;
            let mut thread: Option<i32> = None;

            for (k, v) in map {
                if k.eq_ignore_ascii_case("peer") {
                    peer = Some(weak_to_string(v)?);
                } else if k.eq_ignore_ascii_case("thread") {
                    let t = weak_to_i32(v)?;
                    if t != 0 {
                        thread = Some(t);
                    }
                }
            }

            Ok(RouteTarget {
                peer: peer.unwrap_or_default(),
                thread,
            })
        }
        other => Err(CoreError::ExprError(format!(
            "expected string or destination map, got {}",
            other.type_name()
        ))),
    }
}

fn weak_to_string(v: &ExprValue) -> Result<String, CoreError> {
    match v {
        ExprValue::String(s) => Ok(s.clone()),
        ExprValue::Int(i) => Ok(i.to_string()),
        ExprValue::Float(f) => Ok(f.to_string()),
        ExprValue::Bool(b) => Ok(b.to_string()),
        ExprValue::Nil => Ok(String::new()),
        other => Err(CoreError::ExprError(format!(
            "cannot WeakDecode {} as string",
            other.type_name()
        ))),
    }
}

fn weak_to_i32(v: &ExprValue) -> Result<i32, CoreError> {
    match v {
        ExprValue::Int(i) => i32::try_from(*i)
            .map_err(|_| CoreError::ExprError(format!("thread {i} out of i32 range"))),
        ExprValue::Float(f) => Ok(*f as i32),
        ExprValue::String(s) => {
            if s.trim().is_empty() {
                Ok(0)
            } else {
                s.trim().parse::<i32>().map_err(|e| {
                    CoreError::ExprError(format!("cannot WeakDecode '{s}' as int: {e}"))
                })
            }
        }
        ExprValue::Bool(b) => Ok(i32::from(*b)),
        ExprValue::Nil => Ok(0),
        other => Err(CoreError::ExprError(format!(
            "cannot WeakDecode {} as int",
            other.type_name()
        ))),
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    Bool(bool),
    Nil,
    Ident(String),
    Hash,
    Dot,
    OptDot,
    OptBracket,
    Range,
    Question,
    Elvis,
    NilCoal,
    Pipe,
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Pow,
    Caret,
    Bang,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Colon,
    Semi,
    Assign,
}

fn lex_expr(src: &str) -> Result<Vec<Token>, CoreError> {
    let mut tokens = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let ch = src[i..]
            .chars()
            .next()
            .ok_or_else(|| CoreError::ExprError("invalid UTF-8 in expression".to_string()))?;
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }

        // Comments
        if src[i..].starts_with("//") {
            if let Some(nl) = src[i..].find('\n') {
                i += nl + 1;
            } else {
                break;
            }
            continue;
        }
        if src[i..].starts_with("/*") {
            let end = src[i + 2..]
                .find("*/")
                .ok_or_else(|| CoreError::ExprError("unterminated block comment".to_string()))?;
            i += 2 + end + 2;
            continue;
        }

        // Bytes literal b"..." / b'...'
        if (src[i..].starts_with("b\"") || src[i..].starts_with("b'"))
            && let Some(quote) = src[i + 1..].chars().next()
        {
            let (s, consumed) = read_quoted_string(&src[i + 1..], quote)?;
            tokens.push(Token::Bytes(s.into_bytes()));
            i += 1 + consumed;
            continue;
        }

        match ch {
            '"' | '\'' | '`' => {
                let (s, consumed) = read_quoted_string(&src[i..], ch)?;
                tokens.push(Token::Str(s));
                i += consumed;
            }
            '#' => {
                tokens.push(Token::Hash);
                i += 1;
            }
            '(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            ')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            '[' => {
                tokens.push(Token::LBracket);
                i += 1;
            }
            ']' => {
                tokens.push(Token::RBracket);
                i += 1;
            }
            '{' => {
                tokens.push(Token::LBrace);
                i += 1;
            }
            '}' => {
                tokens.push(Token::RBrace);
                i += 1;
            }
            ',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            ':' => {
                tokens.push(Token::Colon);
                i += 1;
            }
            ';' => {
                tokens.push(Token::Semi);
                i += 1;
            }
            '+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            '-' => {
                tokens.push(Token::Minus);
                i += 1;
            }
            '/' => {
                tokens.push(Token::Slash);
                i += 1;
            }
            '%' => {
                tokens.push(Token::Percent);
                i += 1;
            }
            '^' => {
                tokens.push(Token::Caret);
                i += 1;
            }
            '*' => {
                if src[i..].starts_with("**") {
                    tokens.push(Token::Pow);
                    i += 2;
                } else {
                    tokens.push(Token::Star);
                    i += 1;
                }
            }
            '|' => {
                if src[i..].starts_with("||") {
                    tokens.push(Token::Or);
                    i += 2;
                } else {
                    tokens.push(Token::Pipe);
                    i += 1;
                }
            }
            '&' => {
                if src[i..].starts_with("&&") {
                    tokens.push(Token::And);
                    i += 2;
                } else {
                    return Err(CoreError::ExprError(
                        "unexpected '&' (use '&&')".to_string(),
                    ));
                }
            }
            '=' => {
                if src[i..].starts_with("==") {
                    tokens.push(Token::Eq);
                    i += 2;
                } else {
                    tokens.push(Token::Assign);
                    i += 1;
                }
            }
            '!' => {
                if src[i..].starts_with("!=") {
                    tokens.push(Token::Ne);
                    i += 2;
                } else {
                    tokens.push(Token::Bang);
                    i += 1;
                }
            }
            '<' => {
                if src[i..].starts_with("<=") {
                    tokens.push(Token::Le);
                    i += 2;
                } else {
                    tokens.push(Token::Lt);
                    i += 1;
                }
            }
            '>' => {
                if src[i..].starts_with(">=") {
                    tokens.push(Token::Ge);
                    i += 2;
                } else {
                    tokens.push(Token::Gt);
                    i += 1;
                }
            }
            '?' => {
                if src[i..].starts_with("??") {
                    tokens.push(Token::NilCoal);
                    i += 2;
                } else if src[i..].starts_with("?:") {
                    tokens.push(Token::Elvis);
                    i += 2;
                } else if src[i..].starts_with("?.") {
                    tokens.push(Token::OptDot);
                    i += 2;
                } else if src[i..].starts_with("?[") {
                    tokens.push(Token::OptBracket);
                    i += 2;
                } else {
                    tokens.push(Token::Question);
                    i += 1;
                }
            }
            '.' => {
                if src[i..].starts_with("..") {
                    tokens.push(Token::Range);
                    i += 2;
                } else if bytes.get(i + 1).is_some_and(|b| b.is_ascii_digit()) {
                    let (tok, consumed) = read_number(&src[i..])?;
                    tokens.push(tok);
                    i += consumed;
                } else {
                    tokens.push(Token::Dot);
                    i += 1;
                }
            }
            c if c.is_ascii_digit() => {
                let (tok, consumed) = read_number(&src[i..])?;
                tokens.push(tok);
                i += consumed;
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let end = src[i..]
                    .find(|x: char| !(x.is_ascii_alphanumeric() || x == '_'))
                    .unwrap_or(src.len() - i);
                let ident = &src[i..i + end];
                let tok = match ident {
                    "true" => Token::Bool(true),
                    "false" => Token::Bool(false),
                    "nil" => Token::Nil,
                    _ => Token::Ident(ident.to_string()),
                };
                tokens.push(tok);
                i += end;
            }
            other => {
                return Err(CoreError::ExprError(format!(
                    "unexpected character '{other}' in expression"
                )));
            }
        }
    }

    Ok(tokens)
}

fn read_quoted_string(s: &str, quote: char) -> Result<(String, usize), CoreError> {
    let mut out = String::new();
    let mut iter = s[1..].char_indices();
    while let Some((idx, ch)) = iter.next() {
        if quote == '`' {
            if ch == '`' {
                return Ok((out, 1 + idx + 1));
            }
            out.push(ch);
            continue;
        }
        if ch == quote {
            return Ok((out, 1 + idx + 1));
        }
        if ch == '\\' {
            let (_, esc) = iter
                .next()
                .ok_or_else(|| CoreError::ExprError("unterminated escape sequence".to_string()))?;
            match esc {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                'x' => {
                    let h1 = iter
                        .next()
                        .map(|(_, c)| c)
                        .ok_or_else(|| CoreError::ExprError("incomplete \\x escape".to_string()))?;
                    let h2 = iter
                        .next()
                        .map(|(_, c)| c)
                        .ok_or_else(|| CoreError::ExprError("incomplete \\x escape".to_string()))?;
                    let byte = u8::from_str_radix(&format!("{h1}{h2}"), 16)
                        .map_err(|_| CoreError::ExprError("invalid \\x hex escape".to_string()))?;
                    out.push(byte as char);
                }
                'u' => {
                    let mut hex = String::with_capacity(4);
                    for _ in 0..4 {
                        let (_, c) = iter.next().ok_or_else(|| {
                            CoreError::ExprError("incomplete \\u escape".to_string())
                        })?;
                        hex.push(c);
                    }
                    let code = u32::from_str_radix(&hex, 16)
                        .map_err(|_| CoreError::ExprError("invalid \\u hex escape".to_string()))?;
                    let uc = char::from_u32(code).ok_or_else(|| {
                        CoreError::ExprError("invalid unicode scalar in \\u".to_string())
                    })?;
                    out.push(uc);
                }
                other => out.push(other),
            }
        } else {
            out.push(ch);
        }
    }
    Err(CoreError::ExprError(
        "unterminated string literal".to_string(),
    ))
}

fn read_number(s: &str) -> Result<(Token, usize), CoreError> {
    if s.starts_with("0x") || s.starts_with("0X") {
        let end = 2 + s[2..]
            .find(|c: char| !(c.is_ascii_hexdigit() || c == '_'))
            .unwrap_or(s.len() - 2);
        let cleaned = s[2..end].replace('_', "");
        let val = i64::from_str_radix(&cleaned, 16)
            .map_err(|e| CoreError::ExprError(format!("invalid hex literal: {e}")))?;
        return Ok((Token::Int(val), end));
    }
    if s.starts_with("0o") || s.starts_with("0O") {
        let end = 2 + s[2..]
            .find(|c: char| !(matches!(c, '0'..='7') || c == '_'))
            .unwrap_or(s.len() - 2);
        let cleaned = s[2..end].replace('_', "");
        let val = i64::from_str_radix(&cleaned, 8)
            .map_err(|e| CoreError::ExprError(format!("invalid octal literal: {e}")))?;
        return Ok((Token::Int(val), end));
    }
    if s.starts_with("0b") || s.starts_with("0B") {
        let end = 2 + s[2..]
            .find(|c: char| !(c == '0' || c == '1' || c == '_'))
            .unwrap_or(s.len() - 2);
        let cleaned = s[2..end].replace('_', "");
        let val = i64::from_str_radix(&cleaned, 2)
            .map_err(|e| CoreError::ExprError(format!("invalid binary literal: {e}")))?;
        return Ok((Token::Int(val), end));
    }

    let bytes = s.as_bytes();
    let mut i = 0;
    let mut is_float = false;

    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
        i += 1;
    }
    // Note: do NOT treat `1..3` as float `1.` followed by `.3`!
    if i < bytes.len() && bytes[i] == b'.' && bytes.get(i + 1) != Some(&b'.') {
        is_float = true;
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        is_float = true;
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
    }

    let cleaned = s[..i].replace('_', "");
    if is_float {
        let f = cleaned
            .parse::<f64>()
            .map_err(|e| CoreError::ExprError(format!("invalid float literal '{cleaned}': {e}")))?;
        Ok((Token::Float(f), i))
    } else {
        let val = cleaned
            .parse::<i64>()
            .map_err(|e| CoreError::ExprError(format!("invalid int literal '{cleaned}': {e}")))?;
        Ok((Token::Int(val), i))
    }
}

#[derive(Debug, Clone)]
enum ExprNode {
    Literal(ExprValue),
    Ident(String),
    Pointer,
    PointerField(String),
    PointerIndex,
    Array(Vec<ExprNode>),
    Map(Vec<(ExprNode, ExprNode)>),
    Let {
        name: String,
        value: Box<ExprNode>,
        body: Box<ExprNode>,
    },
    Conditional {
        cond: Box<ExprNode>,
        then_branch: Box<ExprNode>,
        else_branch: Box<ExprNode>,
    },
    Elvis {
        left: Box<ExprNode>,
        fallback: Box<ExprNode>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<ExprNode>,
    },
    Binary {
        op: BinaryOp,
        left: Box<ExprNode>,
        right: Box<ExprNode>,
    },
    MatchesLiteral {
        left: Box<ExprNode>,
        pattern: String,
        regex_cell: Arc<OnceLock<Result<Regex, String>>>,
        negated: bool,
    },
    ChainedCmp {
        terms: Vec<ExprNode>,
        ops: Vec<CmpOp>,
    },
    Member {
        target: Box<ExprNode>,
        field: String,
        optional: bool,
    },
    Index {
        target: Box<ExprNode>,
        index: Box<ExprNode>,
        optional: bool,
    },
    Slice {
        target: Box<ExprNode>,
        from: Option<Box<ExprNode>>,
        to: Option<Box<ExprNode>>,
    },
    Call {
        name: String,
        args: Vec<ExprNode>,
    },
    MethodCall {
        target: Box<ExprNode>,
        method: String,
        args: Vec<ExprNode>,
    },
}

impl ExprNode {
    fn is_leaf(&self) -> bool {
        matches!(
            self,
            Self::Literal(_)
                | Self::Ident(_)
                | Self::Pointer
                | Self::PointerField(_)
                | Self::PointerIndex
        )
    }
}

impl Drop for ExprNode {
    fn drop(&mut self) {
        if self.is_leaf() {
            return;
        }
        let mut stack = Vec::new();
        drain_expr_children(self, &mut stack);
        while let Some(mut node) = stack.pop() {
            drain_expr_children(&mut node, &mut stack);
        }
    }
}

fn take_expr_box(boxed: &mut Box<ExprNode>, stack: &mut Vec<ExprNode>) {
    if !boxed.is_leaf() {
        stack.push(std::mem::replace(boxed.as_mut(), ExprNode::Pointer));
    }
}

fn take_expr_vec(vec: &mut Vec<ExprNode>, stack: &mut Vec<ExprNode>) {
    if !vec.is_empty() {
        for item in std::mem::take(vec) {
            if !item.is_leaf() {
                stack.push(item);
            }
        }
    }
}

fn drain_expr_children(node: &mut ExprNode, stack: &mut Vec<ExprNode>) {
    match node {
        ExprNode::Literal(_)
        | ExprNode::Ident(_)
        | ExprNode::Pointer
        | ExprNode::PointerField(_)
        | ExprNode::PointerIndex => {}
        ExprNode::Array(items) => {
            take_expr_vec(items, stack);
        }
        ExprNode::Map(entries) => {
            if !entries.is_empty() {
                for (k, v) in std::mem::take(entries) {
                    if !k.is_leaf() {
                        stack.push(k);
                    }
                    if !v.is_leaf() {
                        stack.push(v);
                    }
                }
            }
        }
        ExprNode::Let { value, body, .. } => {
            take_expr_box(value, stack);
            take_expr_box(body, stack);
        }
        ExprNode::Conditional {
            cond,
            then_branch,
            else_branch,
        } => {
            take_expr_box(cond, stack);
            take_expr_box(then_branch, stack);
            take_expr_box(else_branch, stack);
        }
        ExprNode::Elvis { left, fallback } => {
            take_expr_box(left, stack);
            take_expr_box(fallback, stack);
        }
        ExprNode::Unary { expr, .. } => {
            take_expr_box(expr, stack);
        }
        ExprNode::Binary { left, right, .. } => {
            take_expr_box(left, stack);
            take_expr_box(right, stack);
        }
        ExprNode::MatchesLiteral { left, .. } => {
            take_expr_box(left, stack);
        }
        ExprNode::ChainedCmp { terms, .. } => {
            take_expr_vec(terms, stack);
        }
        ExprNode::Member { target, .. } => {
            take_expr_box(target, stack);
        }
        ExprNode::Index { target, index, .. } => {
            take_expr_box(target, stack);
            take_expr_box(index, stack);
        }
        ExprNode::Slice { target, from, to } => {
            take_expr_box(target, stack);
            if let Some(mut f) = from.take() {
                take_expr_box(&mut f, stack);
            }
            if let Some(mut t) = to.take() {
                take_expr_box(&mut t, stack);
            }
        }
        ExprNode::Call { args, .. } => {
            take_expr_vec(args, stack);
        }
        ExprNode::MethodCall { target, args, .. } => {
            take_expr_box(target, stack);
            take_expr_vec(args, stack);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnaryOp {
    Neg,
    Pos,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinaryOp {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    In,
    NotIn,
    Matches,
    NotMatches,
    Contains,
    NotContains,
    StartsWith,
    NotStartsWith,
    EndsWith,
    NotEndsWith,
    Range,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    NilCoalesce,
}

impl BinaryOp {
    fn is_comparison(self) -> Option<CmpOp> {
        match self {
            Self::Eq => Some(CmpOp::Eq),
            Self::Ne => Some(CmpOp::Ne),
            Self::Lt => Some(CmpOp::Lt),
            Self::Le => Some(CmpOp::Le),
            Self::Gt => Some(CmpOp::Gt),
            Self::Ge => Some(CmpOp::Ge),
            _ => None,
        }
    }
}

struct ExprParser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
}

impl<'a> ExprParser<'a> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_at(&self, offset: usize) -> Option<&Token> {
        self.tokens.get(self.pos + offset)
    }

    fn next(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn expect(&mut self, expected: &Token) -> Result<(), CoreError> {
        match self.next() {
            Some(ref tok) if tok == expected => Ok(()),
            other => Err(CoreError::ExprError(format!(
                "expected {expected:?}, got {other:?}"
            ))),
        }
    }

    fn parse_expr(&mut self, min_prec: u16) -> Result<ExprNode, CoreError> {
        if self.depth >= MAX_EXPR_DEPTH {
            return Err(CoreError::ExprError(
                "expression nesting depth exceeded".to_string(),
            ));
        }
        self.depth += 1;
        let res = self.parse_expr_inner(min_prec);
        self.depth -= 1;
        res
    }

    fn parse_expr_inner(&mut self, min_prec: u16) -> Result<ExprNode, CoreError> {
        if min_prec == 0 {
            if matches!(self.peek(), Some(Token::Ident(s)) if s == "let")
                && matches!(self.peek_at(1), Some(Token::Ident(_)))
                && matches!(self.peek_at(2), Some(Token::Assign))
            {
                self.next(); // let
                let Some(Token::Ident(name)) = self.next() else {
                    unreachable!();
                };
                self.next(); // =
                let value = self.parse_expr(0)?;
                self.expect(&Token::Semi)?;
                let body = self.parse_expr(0)?;
                return Ok(ExprNode::Let {
                    name,
                    value: Box::new(value),
                    body: Box::new(body),
                });
            }

            if matches!(self.peek(), Some(Token::Ident(s)) if s == "if")
                && !matches!(self.peek_at(1), Some(Token::LParen))
            {
                return self.parse_if_expr();
            }
        }

        let mut left = self.parse_prefix()?;
        let mut prev_op: Option<BinaryOp> = None;

        loop {
            if let Some(Token::Pipe) = self.peek()
                && min_prec == 0
            {
                self.next();
                let rhs = self.parse_postfix()?;
                left = desugar_pipe(left, rhs)?;
                prev_op = None;
                continue;
            }

            if let Some(Token::Question) = self.peek()
                && min_prec == 0
            {
                self.next();
                let then_branch = self.parse_expr(0)?;
                self.expect(&Token::Colon)?;
                let else_branch = self.parse_expr(0)?;
                left = ExprNode::Conditional {
                    cond: Box::new(left),
                    then_branch: Box::new(then_branch),
                    else_branch: Box::new(else_branch),
                };
                prev_op = None;
                continue;
            }

            if let Some(Token::Elvis) = self.peek()
                && min_prec == 0
            {
                self.next();
                let fallback = self.parse_expr(0)?;
                left = ExprNode::Elvis {
                    left: Box::new(left),
                    fallback: Box::new(fallback),
                };
                prev_op = None;
                continue;
            }

            let Some((op, prec, is_right_assoc, tok_count)) = self.peek_binary_op() else {
                break;
            };
            if prec < min_prec {
                break;
            }
            if prev_op == Some(BinaryOp::NilCoalesce) && op != BinaryOp::NilCoalesce {
                return Err(CoreError::ExprError(
                    "Operator and coalesce expressions (??) cannot be mixed. Wrap either by parentheses."
                        .to_string(),
                ));
            }
            for _ in 0..tok_count {
                self.next();
            }

            let next_min = if is_right_assoc { prec } else { prec + 1 };
            let mut right = self.parse_expr(next_min)?;

            // Handle chained comparisons (e.g. 1 < x < 10) at precedence 20
            if let Some(cmp_op) = op.is_comparison() {
                let mut terms = vec![left, right];
                let mut ops = vec![cmp_op];
                while let Some((next_op, next_prec, _, n_toks)) = self.peek_binary_op()
                    && next_prec == 20
                    && let Some(next_cmp) = next_op.is_comparison()
                {
                    for _ in 0..n_toks {
                        self.next();
                    }
                    let next_rhs = self.parse_expr(21)?;
                    terms.push(next_rhs);
                    ops.push(next_cmp);
                }
                left = if ops.len() == 1 {
                    ExprNode::Binary {
                        op,
                        left: Box::new(terms.remove(0)),
                        right: Box::new(terms.remove(0)),
                    }
                } else {
                    ExprNode::ChainedCmp { terms, ops }
                };
            } else if matches!(op, BinaryOp::Matches | BinaryOp::NotMatches)
                && let ExprNode::Literal(ExprValue::String(ref mut pattern)) = right
            {
                let pattern = std::mem::take(pattern);
                left = ExprNode::MatchesLiteral {
                    left: Box::new(left),
                    pattern,
                    regex_cell: Arc::new(OnceLock::new()),
                    negated: op == BinaryOp::NotMatches,
                };
            } else {
                left = ExprNode::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                };
            }
            prev_op = Some(op);
        }

        Ok(left)
    }

    fn parse_if_expr(&mut self) -> Result<ExprNode, CoreError> {
        if self.depth >= MAX_EXPR_DEPTH {
            return Err(CoreError::ExprError(
                "expression nesting depth exceeded".to_string(),
            ));
        }
        self.depth += 1;
        let res = self.parse_if_expr_inner();
        self.depth -= 1;
        res
    }

    fn parse_if_expr_inner(&mut self) -> Result<ExprNode, CoreError> {
        self.next(); // if
        let cond = self.parse_expr(0)?;
        self.expect(&Token::LBrace)?;
        let then_branch = self.parse_expr(0)?;
        self.expect(&Token::RBrace)?;
        match self.next() {
            Some(Token::Ident(s)) if s == "else" => {}
            other => {
                return Err(CoreError::ExprError(format!(
                    "expected 'else' in if expression, got {other:?}"
                )));
            }
        }
        let else_branch = if matches!(self.peek(), Some(Token::Ident(s)) if s == "if") {
            self.parse_if_expr()?
        } else {
            self.expect(&Token::LBrace)?;
            let e = self.parse_expr(0)?;
            self.expect(&Token::RBrace)?;
            e
        };
        Ok(ExprNode::Conditional {
            cond: Box::new(cond),
            then_branch: Box::new(then_branch),
            else_branch: Box::new(else_branch),
        })
    }

    fn peek_binary_op(&self) -> Option<(BinaryOp, u16, bool, usize)> {
        match self.peek()? {
            Token::Or => Some((BinaryOp::Or, 10, false, 1)),
            Token::And => Some((BinaryOp::And, 15, false, 1)),
            Token::Eq => Some((BinaryOp::Eq, 20, false, 1)),
            Token::Ne => Some((BinaryOp::Ne, 20, false, 1)),
            Token::Lt => Some((BinaryOp::Lt, 20, false, 1)),
            Token::Le => Some((BinaryOp::Le, 20, false, 1)),
            Token::Gt => Some((BinaryOp::Gt, 20, false, 1)),
            Token::Ge => Some((BinaryOp::Ge, 20, false, 1)),
            Token::Range => Some((BinaryOp::Range, 25, false, 1)),
            Token::Plus => Some((BinaryOp::Add, 30, false, 1)),
            Token::Minus => Some((BinaryOp::Sub, 30, false, 1)),
            Token::Star => Some((BinaryOp::Mul, 60, false, 1)),
            Token::Slash => Some((BinaryOp::Div, 60, false, 1)),
            Token::Percent => Some((BinaryOp::Mod, 60, false, 1)),
            Token::Pow | Token::Caret => Some((BinaryOp::Pow, 100, true, 1)),
            Token::NilCoal => Some((BinaryOp::NilCoalesce, 500, false, 1)),
            Token::Ident(s) => match s.as_str() {
                "or" => Some((BinaryOp::Or, 10, false, 1)),
                "and" => Some((BinaryOp::And, 15, false, 1)),
                "in" => Some((BinaryOp::In, 20, false, 1)),
                "matches" => Some((BinaryOp::Matches, 20, false, 1)),
                "contains" => Some((BinaryOp::Contains, 20, false, 1)),
                "startsWith" => Some((BinaryOp::StartsWith, 20, false, 1)),
                "endsWith" => Some((BinaryOp::EndsWith, 20, false, 1)),
                "not" => match self.peek_at(1) {
                    Some(Token::Ident(op2)) => match op2.as_str() {
                        "in" => Some((BinaryOp::NotIn, 20, false, 2)),
                        "matches" => Some((BinaryOp::NotMatches, 20, false, 2)),
                        "contains" => Some((BinaryOp::NotContains, 20, false, 2)),
                        "startsWith" => Some((BinaryOp::NotStartsWith, 20, false, 2)),
                        "endsWith" => Some((BinaryOp::NotEndsWith, 20, false, 2)),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    }

    fn parse_prefix(&mut self) -> Result<ExprNode, CoreError> {
        match self.peek() {
            Some(Token::Bang) => {
                self.next();
                let inner = self.parse_expr(50)?;
                Ok(ExprNode::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(inner),
                })
            }
            Some(Token::Ident(s)) if s == "not" => {
                self.next();
                let inner = self.parse_expr(50)?;
                Ok(ExprNode::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(inner),
                })
            }
            Some(Token::Minus) => {
                self.next();
                let inner = self.parse_expr(90)?;
                Ok(ExprNode::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(inner),
                })
            }
            Some(Token::Plus) => {
                self.next();
                let inner = self.parse_expr(90)?;
                Ok(ExprNode::Unary {
                    op: UnaryOp::Pos,
                    expr: Box::new(inner),
                })
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<ExprNode, CoreError> {
        let mut node = self.parse_primary()?;

        loop {
            match self.peek() {
                Some(Token::Dot) => {
                    self.next();
                    let field = self.expect_ident()?;
                    if matches!(self.peek(), Some(Token::LParen)) {
                        let args = self.parse_call_args()?;
                        node = ExprNode::MethodCall {
                            target: Box::new(node),
                            method: field,
                            args,
                        };
                    } else {
                        node = ExprNode::Member {
                            target: Box::new(node),
                            field,
                            optional: false,
                        };
                    }
                }
                Some(Token::OptDot) => {
                    self.next();
                    let field = self.expect_ident()?;
                    node = ExprNode::Member {
                        target: Box::new(node),
                        field,
                        optional: true,
                    };
                }
                Some(Token::LBracket) | Some(Token::OptBracket) => {
                    let optional = matches!(self.next(), Some(Token::OptBracket));
                    if !optional && matches!(self.peek(), Some(Token::Colon)) {
                        self.next();
                        let to = if matches!(self.peek(), Some(Token::RBracket)) {
                            None
                        } else {
                            Some(Box::new(self.parse_expr(0)?))
                        };
                        self.expect(&Token::RBracket)?;
                        node = ExprNode::Slice {
                            target: Box::new(node),
                            from: None,
                            to,
                        };
                    } else {
                        let first = self.parse_expr(0)?;
                        if !optional && matches!(self.peek(), Some(Token::Colon)) {
                            self.next();
                            let to = if matches!(self.peek(), Some(Token::RBracket)) {
                                None
                            } else {
                                Some(Box::new(self.parse_expr(0)?))
                            };
                            self.expect(&Token::RBracket)?;
                            node = ExprNode::Slice {
                                target: Box::new(node),
                                from: Some(Box::new(first)),
                                to,
                            };
                        } else {
                            self.expect(&Token::RBracket)?;
                            node = ExprNode::Index {
                                target: Box::new(node),
                                index: Box::new(first),
                                optional,
                            };
                        }
                    }
                }
                Some(Token::LParen) => {
                    let args = self.parse_call_args()?;
                    match &mut node {
                        ExprNode::Ident(name) => {
                            let name = std::mem::take(name);
                            node = ExprNode::Call { name, args };
                        }
                        ExprNode::Member {
                            target,
                            field,
                            optional: false,
                        } => {
                            let field = std::mem::take(field);
                            let inner = std::mem::replace(target.as_mut(), ExprNode::Pointer);
                            node = ExprNode::MethodCall {
                                target: Box::new(inner),
                                method: field,
                                args,
                            };
                        }
                        _ => {
                            return Err(CoreError::ExprError(
                                "call target must be function or method name".to_string(),
                            ));
                        }
                    }
                }
                _ => break,
            }
        }
        Ok(node)
    }

    fn parse_call_args(&mut self) -> Result<Vec<ExprNode>, CoreError> {
        self.expect(&Token::LParen)?;
        let mut args = Vec::new();
        while !matches!(self.peek(), Some(Token::RParen)) {
            // Support `{ predicate }` lambda syntax inside higher-order calls without
            // hijacking map literals like `keys({a: 1})` or `toJSON({})`.
            let is_map_literal = matches!(self.peek(), Some(Token::LBrace))
                && (matches!(self.peek_at(1), Some(Token::RBrace))
                    || (matches!(
                        self.peek_at(1),
                        Some(Token::Ident(_) | Token::Str(_) | Token::Int(_) | Token::Float(_))
                    ) && matches!(self.peek_at(2), Some(Token::Colon))));

            if matches!(self.peek(), Some(Token::LBrace)) && !is_map_literal {
                self.next();
                let pred = self.parse_expr(0)?;
                self.expect(&Token::RBrace)?;
                args.push(pred);
            } else {
                args.push(self.parse_expr(0)?);
            }
            if matches!(self.peek(), Some(Token::Comma)) {
                self.next();
            } else {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(args)
    }

    fn parse_primary(&mut self) -> Result<ExprNode, CoreError> {
        match self.next() {
            Some(Token::Int(i)) => Ok(ExprNode::Literal(ExprValue::Int(i))),
            Some(Token::Float(f)) => Ok(ExprNode::Literal(ExprValue::Float(f))),
            Some(Token::Str(s)) => Ok(ExprNode::Literal(ExprValue::String(s))),
            Some(Token::Bytes(b)) => Ok(ExprNode::Literal(ExprValue::Bytes(b))),
            Some(Token::Bool(b)) => Ok(ExprNode::Literal(ExprValue::Bool(b))),
            Some(Token::Nil) => Ok(ExprNode::Literal(ExprValue::Nil)),
            Some(Token::Ident(name)) => Ok(ExprNode::Ident(name)),
            Some(Token::Hash) => {
                if matches!(self.peek(), Some(Token::Ident(s)) if s == "index") {
                    self.next();
                    Ok(ExprNode::PointerIndex)
                } else {
                    Ok(ExprNode::Pointer)
                }
            }
            Some(Token::Dot) => {
                // Predicate field shorthand `.Name`
                let field = self.expect_ident()?;
                Ok(ExprNode::PointerField(field))
            }
            Some(Token::LParen) => {
                let inner = self.parse_expr(0)?;
                self.expect(&Token::RParen)?;
                Ok(inner)
            }
            Some(Token::LBracket) => {
                let mut items = Vec::new();
                while !matches!(self.peek(), Some(Token::RBracket)) {
                    items.push(self.parse_expr(0)?);
                    if matches!(self.peek(), Some(Token::Comma)) {
                        self.next();
                    } else {
                        break;
                    }
                }
                self.expect(&Token::RBracket)?;
                Ok(ExprNode::Array(items))
            }
            Some(Token::LBrace) => {
                let mut entries = Vec::new();
                while !matches!(self.peek(), Some(Token::RBrace)) {
                    let key_node = match self.peek() {
                        Some(Token::Ident(_)) => {
                            let Some(Token::Ident(k)) = self.next() else {
                                unreachable!();
                            };
                            ExprNode::Literal(ExprValue::String(k))
                        }
                        Some(Token::Str(_)) | Some(Token::Int(_)) | Some(Token::Float(_)) => {
                            self.parse_primary()?
                        }
                        Some(Token::LParen) => {
                            self.next();
                            let k = self.parse_expr(0)?;
                            self.expect(&Token::RParen)?;
                            k
                        }
                        other => {
                            return Err(CoreError::ExprError(format!(
                                "invalid map key token {other:?}"
                            )));
                        }
                    };
                    self.expect(&Token::Colon)?;
                    let val_node = self.parse_expr(0)?;
                    entries.push((key_node, val_node));
                    if matches!(self.peek(), Some(Token::Comma)) {
                        self.next();
                    } else {
                        break;
                    }
                }
                self.expect(&Token::RBrace)?;
                Ok(ExprNode::Map(entries))
            }
            other => Err(CoreError::ExprError(format!(
                "unexpected token {other:?} in expression"
            ))),
        }
    }

    fn expect_ident(&mut self) -> Result<String, CoreError> {
        match self.next() {
            Some(Token::Ident(s)) => Ok(s),
            other => Err(CoreError::ExprError(format!(
                "expected identifier, got {other:?}"
            ))),
        }
    }
}

fn desugar_pipe(left: ExprNode, mut right: ExprNode) -> Result<ExprNode, CoreError> {
    match &mut right {
        ExprNode::Call { name, args } => {
            let name = std::mem::take(name);
            let mut args = std::mem::take(args);
            args.insert(0, left);
            Ok(ExprNode::Call { name, args })
        }
        ExprNode::Ident(name) => {
            let name = std::mem::take(name);
            Ok(ExprNode::Call {
                name,
                args: vec![left],
            })
        }
        ExprNode::MethodCall {
            target,
            method,
            args,
        } => {
            let inner = std::mem::replace(target.as_mut(), ExprNode::Pointer);
            let method = std::mem::take(method);
            let mut args = std::mem::take(args);
            args.insert(0, left);
            Ok(ExprNode::MethodCall {
                target: Box::new(inner),
                method,
                args,
            })
        }
        _ => Err(CoreError::ExprError(
            "right side of '|' pipe must be a function call".to_string(),
        )),
    }
}

#[derive(Debug, Clone)]
struct PointerCtx {
    elem: ExprValue,
    index: i64,
}

fn eval_node(
    node: &ExprNode,
    env: &dyn ExprEnv,
    scopes: &mut Vec<(String, ExprValue)>,
    ptr: Option<&PointerCtx>,
    depth: usize,
) -> Result<ExprValue, CoreError> {
    if depth >= MAX_EXPR_DEPTH {
        return Err(CoreError::ExprError(
            "expression evaluation recursion depth exceeded".to_string(),
        ));
    }
    let next_depth = depth + 1;
    match node {
        ExprNode::Literal(v) => Ok(v.clone()),
        ExprNode::Ident(name) => Ok(resolve_ident(name, env, scopes, ptr)),
        ExprNode::Pointer => ptr
            .map(|p| p.elem.clone())
            .ok_or_else(|| CoreError::ExprError("'#' used outside predicate".to_string())),
        ExprNode::PointerIndex => ptr
            .map(|p| ExprValue::Int(p.index))
            .ok_or_else(|| CoreError::ExprError("'#index' used outside predicate".to_string())),
        ExprNode::PointerField(field) => eval_pointer_field(field, ptr),
        ExprNode::Array(items) => eval_array_literal(items, env, scopes, ptr, next_depth),
        ExprNode::Map(entries) => eval_map_literal(entries, env, scopes, ptr, next_depth),
        ExprNode::Let { name, value, body } => {
            let val = eval_node(value, env, scopes, ptr, next_depth)?;
            scopes.push((name.clone(), val));
            let res = eval_node(body, env, scopes, ptr, next_depth);
            scopes.pop();
            res
        }
        ExprNode::Conditional {
            cond,
            then_branch,
            else_branch,
        } => {
            if eval_node(cond, env, scopes, ptr, next_depth)?.as_bool()? {
                eval_node(then_branch, env, scopes, ptr, next_depth)
            } else {
                eval_node(else_branch, env, scopes, ptr, next_depth)
            }
        }
        ExprNode::Elvis { left, fallback } => {
            let v = eval_node(left, env, scopes, ptr, next_depth)?;
            if is_expr_falsy(&v) {
                eval_node(fallback, env, scopes, ptr, next_depth)
            } else {
                Ok(v)
            }
        }
        ExprNode::Unary { op, expr } => {
            let v = eval_node(expr, env, scopes, ptr, next_depth)?;
            apply_unary(*op, v)
        }
        ExprNode::Binary { op, left, right } => {
            eval_binary(*op, left, right, env, scopes, ptr, next_depth)
        }
        ExprNode::MatchesLiteral {
            left,
            pattern,
            regex_cell,
            negated,
        } => {
            let subject = eval_node(left, env, scopes, ptr, next_depth)?;
            eval_matches_literal(&subject, pattern, regex_cell, *negated)
        }
        ExprNode::ChainedCmp { terms, ops } => {
            eval_chained_cmp(terms, ops, env, scopes, ptr, next_depth)
        }
        ExprNode::Member {
            target,
            field,
            optional,
        } => {
            if let ExprNode::Ident(root) = target.as_ref()
                && !scopes.iter().any(|(k, _)| k == root)
                && let Some(val) = env.resolve_member(root, field)
            {
                return Ok(val);
            }
            let obj = eval_node(target, env, scopes, ptr, next_depth)?;
            access_member(&obj, field, *optional)
        }
        ExprNode::Index {
            target,
            index,
            optional,
        } => {
            let obj = eval_node(target, env, scopes, ptr, next_depth)?;
            if *optional && obj.is_nil() {
                return Ok(ExprValue::Nil);
            }
            let idx_val = eval_node(index, env, scopes, ptr, next_depth)?;
            index_value(&obj, &idx_val, *optional)
        }
        ExprNode::Slice { target, from, to } => eval_slice_node(
            target,
            from.as_deref(),
            to.as_deref(),
            env,
            scopes,
            ptr,
            next_depth,
        ),
        ExprNode::Call { name, args } => {
            eval_builtin_call(name, args, env, scopes, ptr, next_depth)
        }
        ExprNode::MethodCall {
            target,
            method,
            args,
        } => eval_method_call_node(target, method, args, env, scopes, ptr, next_depth),
    }
}

#[inline(never)]
fn resolve_ident(
    name: &str,
    env: &dyn ExprEnv,
    scopes: &[(String, ExprValue)],
    ptr: Option<&PointerCtx>,
) -> ExprValue {
    for (k, v) in scopes.iter().rev() {
        if k == name {
            return v.clone();
        }
    }
    if let Some(v) = env.resolve_ident(name) {
        return v;
    }
    if let Some(p) = ptr
        && let ExprValue::Map(m) = &p.elem
        && let Some(v) = m.get(name)
    {
        return v.clone();
    }
    ExprValue::Nil
}

#[inline(never)]
fn eval_pointer_field(field: &str, ptr: Option<&PointerCtx>) -> Result<ExprValue, CoreError> {
    let Some(p) = ptr else {
        return Err(CoreError::ExprError(format!(
            "'.{field}' used without receiver"
        )));
    };
    access_member(&p.elem, field, false)
}

#[inline(never)]
fn eval_array_literal(
    items: &[ExprNode],
    env: &dyn ExprEnv,
    scopes: &mut Vec<(String, ExprValue)>,
    ptr: Option<&PointerCtx>,
    depth: usize,
) -> Result<ExprValue, CoreError> {
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        out.push(eval_node(it, env, scopes, ptr, depth)?);
    }
    Ok(ExprValue::Array(out))
}

#[inline(never)]
fn eval_map_literal(
    entries: &[(ExprNode, ExprNode)],
    env: &dyn ExprEnv,
    scopes: &mut Vec<(String, ExprValue)>,
    ptr: Option<&PointerCtx>,
    depth: usize,
) -> Result<ExprValue, CoreError> {
    let mut map = BTreeMap::new();
    for (k_node, v_node) in entries {
        let k_val = eval_node(k_node, env, scopes, ptr, depth)?;
        let k_str = match k_val {
            ExprValue::String(s) => s,
            ExprValue::Int(i) => i.to_string(),
            ExprValue::Float(f) => f.to_string(),
            other => {
                return Err(CoreError::ExprError(format!(
                    "map key cannot be {}",
                    other.type_name()
                )));
            }
        };
        let v_val = eval_node(v_node, env, scopes, ptr, depth)?;
        map.insert(k_str, v_val);
    }
    Ok(ExprValue::Map(map))
}

#[inline(never)]
fn is_expr_falsy(v: &ExprValue) -> bool {
    match v {
        ExprValue::Nil => true,
        ExprValue::Bool(b) => !*b,
        ExprValue::Int(i) => *i == 0,
        ExprValue::Float(f) => *f == 0.0,
        ExprValue::String(s) => s.is_empty(),
        ExprValue::Bytes(b) => b.is_empty(),
        ExprValue::Array(a) => a.is_empty(),
        ExprValue::Map(m) => m.is_empty(),
        ExprValue::DateTime(_) | ExprValue::Duration(_) => false,
    }
}

#[inline(never)]
fn apply_unary(op: UnaryOp, v: ExprValue) -> Result<ExprValue, CoreError> {
    match op {
        UnaryOp::Not => Ok(ExprValue::Bool(!v.as_bool()?)),
        UnaryOp::Neg => match v {
            ExprValue::Int(i) => i
                .checked_neg()
                .map(ExprValue::Int)
                .ok_or_else(|| CoreError::ExprError("int negation overflow".into())),
            ExprValue::Float(f) => Ok(ExprValue::Float(-f)),
            other => Err(CoreError::ExprError(format!(
                "cannot negate {}",
                other.type_name()
            ))),
        },
        UnaryOp::Pos => match v {
            ExprValue::Int(_) | ExprValue::Float(_) => Ok(v),
            other => Err(CoreError::ExprError(format!(
                "unary + unsupported for {}",
                other.type_name()
            ))),
        },
    }
}

#[inline(never)]
fn eval_chained_cmp(
    terms: &[ExprNode],
    ops: &[CmpOp],
    env: &dyn ExprEnv,
    scopes: &mut Vec<(String, ExprValue)>,
    ptr: Option<&PointerCtx>,
    depth: usize,
) -> Result<ExprValue, CoreError> {
    let mut prev = eval_node(&terms[0], env, scopes, ptr, depth)?;
    for (idx, cmp_op) in ops.iter().enumerate() {
        let next = eval_node(&terms[idx + 1], env, scopes, ptr, depth)?;
        if !eval_cmp(*cmp_op, &prev, &next)? {
            return Ok(ExprValue::Bool(false));
        }
        prev = next;
    }
    Ok(ExprValue::Bool(true))
}

#[inline(never)]
fn eval_slice_node(
    target: &ExprNode,
    from: Option<&ExprNode>,
    to: Option<&ExprNode>,
    env: &dyn ExprEnv,
    scopes: &mut Vec<(String, ExprValue)>,
    ptr: Option<&PointerCtx>,
    depth: usize,
) -> Result<ExprValue, CoreError> {
    let obj = eval_node(target, env, scopes, ptr, depth)?;
    let from_i = match from {
        Some(n) => Some(eval_node(n, env, scopes, ptr, depth)?.as_i64()?),
        None => None,
    };
    let to_i = match to {
        Some(n) => Some(eval_node(n, env, scopes, ptr, depth)?.as_i64()?),
        None => None,
    };
    slice_value(&obj, from_i, to_i)
}

#[inline(never)]
fn eval_method_call_node(
    target: &ExprNode,
    method: &str,
    args: &[ExprNode],
    env: &dyn ExprEnv,
    scopes: &mut Vec<(String, ExprValue)>,
    ptr: Option<&PointerCtx>,
    depth: usize,
) -> Result<ExprValue, CoreError> {
    let obj = eval_node(target, env, scopes, ptr, depth)?;
    let evaled = eval_builtin_args(args, env, scopes, ptr, depth)?;
    eval_method_call(&obj, method, &evaled)
}

#[inline(never)]
fn eval_binary(
    op: BinaryOp,
    left: &ExprNode,
    right: &ExprNode,
    env: &dyn ExprEnv,
    scopes: &mut Vec<(String, ExprValue)>,
    ptr: Option<&PointerCtx>,
    depth: usize,
) -> Result<ExprValue, CoreError> {
    match op {
        BinaryOp::Or => {
            let l = eval_node(left, env, scopes, ptr, depth)?.as_bool()?;
            if l {
                return Ok(ExprValue::Bool(true));
            }
            let r = eval_node(right, env, scopes, ptr, depth)?.as_bool()?;
            Ok(ExprValue::Bool(r))
        }
        BinaryOp::And => {
            let l = eval_node(left, env, scopes, ptr, depth)?.as_bool()?;
            if !l {
                return Ok(ExprValue::Bool(false));
            }
            let r = eval_node(right, env, scopes, ptr, depth)?.as_bool()?;
            Ok(ExprValue::Bool(r))
        }
        BinaryOp::NilCoalesce => {
            let l = eval_node(left, env, scopes, ptr, depth)?;
            if l.is_nil() {
                eval_node(right, env, scopes, ptr, depth)
            } else {
                Ok(l)
            }
        }
        _ => {
            let l = eval_node(left, env, scopes, ptr, depth)?;
            let r = eval_node(right, env, scopes, ptr, depth)?;
            dispatch_binary_op(op, &l, &r)
        }
    }
}

#[inline(never)]
fn dispatch_binary_op(op: BinaryOp, l: &ExprValue, r: &ExprValue) -> Result<ExprValue, CoreError> {
    match op {
        BinaryOp::Eq => Ok(ExprValue::Bool(eval_cmp(CmpOp::Eq, l, r)?)),
        BinaryOp::Ne => Ok(ExprValue::Bool(eval_cmp(CmpOp::Ne, l, r)?)),
        BinaryOp::Lt => Ok(ExprValue::Bool(eval_cmp(CmpOp::Lt, l, r)?)),
        BinaryOp::Le => Ok(ExprValue::Bool(eval_cmp(CmpOp::Le, l, r)?)),
        BinaryOp::Gt => Ok(ExprValue::Bool(eval_cmp(CmpOp::Gt, l, r)?)),
        BinaryOp::Ge => Ok(ExprValue::Bool(eval_cmp(CmpOp::Ge, l, r)?)),
        BinaryOp::In => Ok(ExprValue::Bool(eval_in(l, r)?)),
        BinaryOp::NotIn => Ok(ExprValue::Bool(!eval_in(l, r)?)),
        BinaryOp::Matches => Ok(ExprValue::Bool(eval_matches(l, r)?)),
        BinaryOp::NotMatches => Ok(ExprValue::Bool(!eval_matches(l, r)?)),
        BinaryOp::Contains => Ok(ExprValue::Bool(l.as_str()?.contains(r.as_str()?))),
        BinaryOp::NotContains => Ok(ExprValue::Bool(!l.as_str()?.contains(r.as_str()?))),
        BinaryOp::StartsWith => Ok(ExprValue::Bool(l.as_str()?.starts_with(r.as_str()?))),
        BinaryOp::NotStartsWith => Ok(ExprValue::Bool(!l.as_str()?.starts_with(r.as_str()?))),
        BinaryOp::EndsWith => Ok(ExprValue::Bool(l.as_str()?.ends_with(r.as_str()?))),
        BinaryOp::NotEndsWith => Ok(ExprValue::Bool(!l.as_str()?.ends_with(r.as_str()?))),
        BinaryOp::Range => {
            let start = l.as_i64()?;
            let end = r.as_i64()?;
            if end < start {
                return Ok(ExprValue::Array(Vec::new()));
            }
            let count = i128::from(end) - i128::from(start) + 1;
            if count > 1_000_000 {
                return Err(CoreError::ExprError("range exceeds 1_000_000 items".into()));
            }
            Ok(ExprValue::Array(
                (start..=end).map(ExprValue::Int).collect(),
            ))
        }
        BinaryOp::Add => eval_add(l, r),
        BinaryOp::Sub => eval_sub(l, r),
        BinaryOp::Mul => eval_mul(l, r),
        BinaryOp::Div => eval_div(l, r),
        BinaryOp::Mod => {
            let a = l.as_i64()?;
            let b = r.as_i64()?;
            if b == 0 {
                return Err(CoreError::ExprError("modulo by zero".into()));
            }
            Ok(ExprValue::Int(a.checked_rem(b).unwrap_or(0)))
        }
        BinaryOp::Pow => match (l, r) {
            (ExprValue::Int(a), ExprValue::Int(b)) => match i32::try_from(*b) {
                Ok(exp) => Ok(ExprValue::Float((*a as f64).powi(exp))),
                Err(_) => Ok(ExprValue::Float((*a as f64).powf(*b as f64))),
            },
            _ => Ok(ExprValue::Float(l.as_f64()?.powf(r.as_f64()?))),
        },
        BinaryOp::Or | BinaryOp::And | BinaryOp::NilCoalesce => unreachable!(),
    }
}

fn eval_cmp(op: CmpOp, l: &ExprValue, r: &ExprValue) -> Result<bool, CoreError> {
    if matches!(op, CmpOp::Eq | CmpOp::Ne) {
        let eq = values_equal(l, r);
        return Ok(if op == CmpOp::Eq { eq } else { !eq });
    }
    let ord = match (l, r) {
        (ExprValue::Int(a), ExprValue::Int(b)) => a.cmp(b),
        (ExprValue::Float(a), ExprValue::Float(b)) => a
            .partial_cmp(b)
            .ok_or_else(|| CoreError::ExprError("NaN comparison".into()))?,
        (ExprValue::Int(a), ExprValue::Float(b)) => (*a as f64)
            .partial_cmp(b)
            .ok_or_else(|| CoreError::ExprError("NaN comparison".into()))?,
        (ExprValue::Float(a), ExprValue::Int(b)) => a
            .partial_cmp(&(*b as f64))
            .ok_or_else(|| CoreError::ExprError("NaN comparison".into()))?,
        (ExprValue::String(a), ExprValue::String(b)) => a.cmp(b),
        (ExprValue::DateTime(a), ExprValue::DateTime(b)) => a.cmp(b),
        (ExprValue::Duration(a), ExprValue::Duration(b)) => a.cmp(b),
        _ => {
            return Err(CoreError::ExprError(format!(
                "cannot compare {} and {}",
                l.type_name(),
                r.type_name()
            )));
        }
    };
    Ok(match op {
        CmpOp::Lt => ord == std::cmp::Ordering::Less,
        CmpOp::Le => ord != std::cmp::Ordering::Greater,
        CmpOp::Gt => ord == std::cmp::Ordering::Greater,
        CmpOp::Ge => ord != std::cmp::Ordering::Less,
        CmpOp::Eq | CmpOp::Ne => unreachable!(),
    })
}

fn values_equal(l: &ExprValue, r: &ExprValue) -> bool {
    match (l, r) {
        (ExprValue::Nil, ExprValue::Nil) => true,
        (ExprValue::Bool(a), ExprValue::Bool(b)) => a == b,
        (ExprValue::Int(a), ExprValue::Int(b)) => a == b,
        (ExprValue::Float(a), ExprValue::Float(b)) => a == b,
        (ExprValue::Int(a), ExprValue::Float(b)) => (*a as f64) == *b,
        (ExprValue::Float(a), ExprValue::Int(b)) => *a == (*b as f64),
        (ExprValue::String(a), ExprValue::String(b)) => a == b,
        (ExprValue::Bytes(a), ExprValue::Bytes(b)) => a == b,
        (ExprValue::Array(a), ExprValue::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| values_equal(x, y))
        }
        (ExprValue::Map(a), ExprValue::Map(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|bv| values_equal(v, bv)))
        }
        (ExprValue::DateTime(a), ExprValue::DateTime(b)) => a == b,
        (ExprValue::Duration(a), ExprValue::Duration(b)) => a == b,
        _ => false,
    }
}

fn eval_in(needle: &ExprValue, haystack: &ExprValue) -> Result<bool, CoreError> {
    match haystack {
        ExprValue::Array(items) => Ok(items.iter().any(|x| values_equal(needle, x))),
        ExprValue::Map(map) => Ok(map.contains_key(needle.as_str()?)),
        other => Err(CoreError::ExprError(format!(
            "'in' requires array or map, got {}",
            other.type_name()
        ))),
    }
}

thread_local! {
    static REGEX_CACHE: RefCell<HashMap<String, Regex>> = RefCell::new(HashMap::new());
}

fn eval_matches_literal(
    subject: &ExprValue,
    pattern: &str,
    regex_cell: &OnceLock<Result<Regex, String>>,
    negated: bool,
) -> Result<ExprValue, CoreError> {
    let s = subject.as_str()?;
    let compiled = regex_cell
        .get_or_init(|| Regex::new(pattern).map_err(|e| format!("invalid regex '{pattern}': {e}")));
    match compiled {
        Ok(re) => {
            let matched = re.is_match(s);
            Ok(ExprValue::Bool(if negated { !matched } else { matched }))
        }
        Err(msg) => Err(CoreError::ExprError(msg.clone())),
    }
}

fn eval_matches(subject: &ExprValue, pattern: &ExprValue) -> Result<bool, CoreError> {
    let s = subject.as_str()?;
    let p = pattern.as_str()?;
    REGEX_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(re) = cache.get(p) {
            return Ok(re.is_match(s));
        }
        let re =
            Regex::new(p).map_err(|e| CoreError::ExprError(format!("invalid regex '{p}': {e}")))?;
        let matched = re.is_match(s);
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(p.to_string(), re);
        Ok(matched)
    })
}

fn eval_add(l: &ExprValue, r: &ExprValue) -> Result<ExprValue, CoreError> {
    match (l, r) {
        (ExprValue::Int(a), ExprValue::Int(b)) => a
            .checked_add(*b)
            .map(ExprValue::Int)
            .ok_or_else(|| CoreError::ExprError("integer addition overflow".into())),
        (ExprValue::Float(a), ExprValue::Float(b)) => Ok(ExprValue::Float(a + b)),
        (ExprValue::Int(a), ExprValue::Float(b)) => Ok(ExprValue::Float(*a as f64 + b)),
        (ExprValue::Float(a), ExprValue::Int(b)) => Ok(ExprValue::Float(a + *b as f64)),
        (ExprValue::String(a), ExprValue::String(b)) => Ok(ExprValue::String(format!("{a}{b}"))),
        (ExprValue::DateTime(ts), ExprValue::Duration(ns))
        | (ExprValue::Duration(ns), ExprValue::DateTime(ts)) => {
            Ok(ExprValue::DateTime(ts.saturating_add(ns / 1_000_000_000)))
        }
        (ExprValue::Duration(a), ExprValue::Duration(b)) => {
            Ok(ExprValue::Duration(a.saturating_add(*b)))
        }
        _ => Err(CoreError::ExprError(format!(
            "cannot add {} and {}",
            l.type_name(),
            r.type_name()
        ))),
    }
}

fn eval_sub(l: &ExprValue, r: &ExprValue) -> Result<ExprValue, CoreError> {
    match (l, r) {
        (ExprValue::Int(a), ExprValue::Int(b)) => a
            .checked_sub(*b)
            .map(ExprValue::Int)
            .ok_or_else(|| CoreError::ExprError("integer subtraction overflow".into())),
        (ExprValue::Float(a), ExprValue::Float(b)) => Ok(ExprValue::Float(a - b)),
        (ExprValue::Int(a), ExprValue::Float(b)) => Ok(ExprValue::Float(*a as f64 - b)),
        (ExprValue::Float(a), ExprValue::Int(b)) => Ok(ExprValue::Float(a - *b as f64)),
        (ExprValue::DateTime(a), ExprValue::DateTime(b)) => {
            let diff_secs = a
                .checked_sub(*b)
                .ok_or_else(|| CoreError::ExprError("datetime subtraction overflow".into()))?;
            Ok(ExprValue::Duration(diff_secs.saturating_mul(1_000_000_000)))
        }
        (ExprValue::DateTime(ts), ExprValue::Duration(ns)) => {
            Ok(ExprValue::DateTime(ts.saturating_sub(ns / 1_000_000_000)))
        }
        (ExprValue::Duration(a), ExprValue::Duration(b)) => {
            Ok(ExprValue::Duration(a.saturating_sub(*b)))
        }
        _ => Err(CoreError::ExprError(format!(
            "cannot subtract {} and {}",
            l.type_name(),
            r.type_name()
        ))),
    }
}

fn eval_mul(l: &ExprValue, r: &ExprValue) -> Result<ExprValue, CoreError> {
    match (l, r) {
        (ExprValue::Int(a), ExprValue::Int(b)) => a
            .checked_mul(*b)
            .map(ExprValue::Int)
            .ok_or_else(|| CoreError::ExprError("integer multiplication overflow".into())),
        (ExprValue::Float(a), ExprValue::Float(b)) => Ok(ExprValue::Float(a * b)),
        (ExprValue::Int(a), ExprValue::Float(b)) => Ok(ExprValue::Float(*a as f64 * b)),
        (ExprValue::Float(a), ExprValue::Int(b)) => Ok(ExprValue::Float(a * *b as f64)),
        _ => Err(CoreError::ExprError(format!(
            "cannot multiply {} and {}",
            l.type_name(),
            r.type_name()
        ))),
    }
}

fn eval_div(l: &ExprValue, r: &ExprValue) -> Result<ExprValue, CoreError> {
    let denom = r.as_f64()?;
    if denom == 0.0 {
        return Err(CoreError::ExprError("division by zero".into()));
    }
    Ok(ExprValue::Float(l.as_f64()? / denom))
}

fn access_member(obj: &ExprValue, field: &str, optional: bool) -> Result<ExprValue, CoreError> {
    match obj {
        ExprValue::Nil if optional => Ok(ExprValue::Nil),
        ExprValue::Map(m) => match m.get(field) {
            Some(v) => Ok(v.clone()),
            None if optional => Ok(ExprValue::Nil),
            None => Ok(ExprValue::Nil),
        },
        _ if optional => Ok(ExprValue::Nil),
        other => Err(CoreError::ExprError(format!(
            "cannot access field '{field}' on {}",
            other.type_name()
        ))),
    }
}

fn index_value(obj: &ExprValue, idx: &ExprValue, optional: bool) -> Result<ExprValue, CoreError> {
    match obj {
        ExprValue::Array(items) => {
            let raw = idx.as_i64()?;
            let len = items.len() as i64;
            let resolved = if raw < 0 { len + raw } else { raw };
            if resolved < 0 || resolved >= len {
                if optional {
                    Ok(ExprValue::Nil)
                } else {
                    Err(CoreError::ExprError(format!(
                        "array index {raw} out of bounds (len {len})"
                    )))
                }
            } else {
                Ok(items[resolved as usize].clone())
            }
        }
        ExprValue::Map(m) => {
            let key = idx.as_str()?;
            Ok(m.get(key).cloned().unwrap_or(ExprValue::Nil))
        }
        other => Err(CoreError::ExprError(format!(
            "type {}[{}] is undefined",
            other.type_name(),
            idx.type_name()
        ))),
    }
}

fn slice_value(
    obj: &ExprValue,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<ExprValue, CoreError> {
    match obj {
        ExprValue::Array(items) => {
            let (s, e) = normalize_slice_bounds(items.len(), from, to)?;
            Ok(ExprValue::Array(items[s..e].to_vec()))
        }
        ExprValue::String(str_val) => {
            let (s, e) = normalize_slice_bounds(str_val.len(), from, to)?;
            if !str_val.is_char_boundary(s) || !str_val.is_char_boundary(e) {
                return Err(CoreError::ExprError("slice splits UTF-8 codepoint".into()));
            }
            Ok(ExprValue::String(str_val[s..e].to_string()))
        }
        other => Err(CoreError::ExprError(format!(
            "cannot slice {}",
            other.type_name()
        ))),
    }
}

fn normalize_slice_bounds(
    len: usize,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<(usize, usize), CoreError> {
    let ilen = len as i64;
    let resolve = |v: i64| if v < 0 { (ilen + v).max(0) } else { v.min(ilen) } as usize;
    let s = from.map(resolve).unwrap_or(0);
    let e = to.map(resolve).unwrap_or(len);
    if s > e {
        return Err(CoreError::ExprError(format!("invalid slice [{s}:{e}]")));
    }
    Ok((s, e))
}

fn eval_method_call(
    obj: &ExprValue,
    method: &str,
    args: &[ExprValue],
) -> Result<ExprValue, CoreError> {
    match (obj, method) {
        (ExprValue::DateTime(ts), "Year") => {
            let zdt = Timestamp::from_second(*ts)
                .map_err(|e| CoreError::ExprError(e.to_string()))?
                .to_zoned(TimeZone::UTC);
            Ok(ExprValue::Int(i64::from(zdt.year())))
        }
        (ExprValue::DateTime(ts), "Month") => {
            let zdt = Timestamp::from_second(*ts)
                .map_err(|e| CoreError::ExprError(e.to_string()))?
                .to_zoned(TimeZone::UTC);
            Ok(ExprValue::Int(i64::from(zdt.month())))
        }
        (ExprValue::DateTime(ts), "Day") => {
            let zdt = Timestamp::from_second(*ts)
                .map_err(|e| CoreError::ExprError(e.to_string()))?
                .to_zoned(TimeZone::UTC);
            Ok(ExprValue::Int(i64::from(zdt.day())))
        }
        (ExprValue::DateTime(ts), "Hour") => {
            let zdt = Timestamp::from_second(*ts)
                .map_err(|e| CoreError::ExprError(e.to_string()))?
                .to_zoned(TimeZone::UTC);
            Ok(ExprValue::Int(i64::from(zdt.hour())))
        }
        (ExprValue::DateTime(ts), "Minute") => {
            let zdt = Timestamp::from_second(*ts)
                .map_err(|e| CoreError::ExprError(e.to_string()))?
                .to_zoned(TimeZone::UTC);
            Ok(ExprValue::Int(i64::from(zdt.minute())))
        }
        (ExprValue::DateTime(ts), "Second") => {
            let zdt = Timestamp::from_second(*ts)
                .map_err(|e| CoreError::ExprError(e.to_string()))?
                .to_zoned(TimeZone::UTC);
            Ok(ExprValue::Int(i64::from(zdt.second())))
        }
        (ExprValue::DateTime(ts), "Unix") => Ok(ExprValue::Int(*ts)),
        (ExprValue::Duration(ns), "Seconds") => Ok(ExprValue::Float(*ns as f64 / 1e9)),
        (ExprValue::Duration(ns), "Minutes") => Ok(ExprValue::Float(*ns as f64 / 60e9)),
        (ExprValue::Duration(ns), "Hours") => Ok(ExprValue::Float(*ns as f64 / 3600e9)),
        (ExprValue::Duration(ns), "Milliseconds") => Ok(ExprValue::Int(*ns / 1_000_000)),
        _ => {
            let _ = args;
            Err(CoreError::ExprError(format!(
                "unsupported method '.{method}' on {}",
                obj.type_name()
            )))
        }
    }
}

fn is_higher_order_builtin(name: &str) -> bool {
    matches!(
        name,
        "all"
            | "none"
            | "any"
            | "one"
            | "filter"
            | "map"
            | "find"
            | "findIndex"
            | "findLast"
            | "findLastIndex"
            | "count"
    )
}

#[inline(never)]
fn eval_builtin_args(
    arg_nodes: &[ExprNode],
    env: &dyn ExprEnv,
    scopes: &mut Vec<(String, ExprValue)>,
    ptr: Option<&PointerCtx>,
    depth: usize,
) -> Result<Vec<ExprValue>, CoreError> {
    let mut args = Vec::with_capacity(arg_nodes.len());
    for a in arg_nodes {
        args.push(eval_node(a, env, scopes, ptr, depth)?);
    }
    Ok(args)
}

#[inline(never)]
fn eval_higher_order_call(
    name: &str,
    arg_nodes: &[ExprNode],
    env: &dyn ExprEnv,
    scopes: &mut Vec<(String, ExprValue)>,
    ptr: Option<&PointerCtx>,
    depth: usize,
) -> Result<ExprValue, CoreError> {
    if arg_nodes.len() != 2 {
        return Err(CoreError::ExprError(format!(
            "{name}() requires 2 arguments (array, predicate)"
        )));
    }
    let seq = eval_node(&arg_nodes[0], env, scopes, ptr, depth)?;
    let ExprValue::Array(items) = seq else {
        return Err(CoreError::ExprError(format!(
            "{name}() first argument must be array"
        )));
    };
    eval_higher_order(name, &items, &arg_nodes[1], env, scopes, depth)
}

#[inline(never)]
fn eval_builtin_call(
    name: &str,
    arg_nodes: &[ExprNode],
    env: &dyn ExprEnv,
    scopes: &mut Vec<(String, ExprValue)>,
    ptr: Option<&PointerCtx>,
    depth: usize,
) -> Result<ExprValue, CoreError> {
    // Isolate higher-order predicate evaluation from the large 50-arm leaf matcher
    if is_higher_order_builtin(name) {
        return eval_higher_order_call(name, arg_nodes, env, scopes, ptr, depth);
    }

    let args = eval_builtin_args(arg_nodes, env, scopes, ptr, depth)?;
    dispatch_builtin_call(name, &args)
}

#[inline(never)]
fn dispatch_builtin_call(name: &str, args: &[ExprValue]) -> Result<ExprValue, CoreError> {
    match name {
        "len" => {
            check_arity(name, args, 1)?;
            let n = match &args[0] {
                ExprValue::String(s) => s.chars().count(),
                ExprValue::Bytes(b) => b.len(),
                ExprValue::Array(a) => a.len(),
                ExprValue::Map(m) => m.len(),
                other => {
                    return Err(CoreError::ExprError(format!(
                        "len() unsupported for {}",
                        other.type_name()
                    )));
                }
            };
            Ok(ExprValue::Int(n as i64))
        }
        "repeat" => {
            const MAX_REPEAT_BYTES: usize = 1024 * 1024;
            check_arity(name, args, 2)?;
            let s = args[0].as_str()?;
            let n = args[1].as_i64()?;
            if !(0..=100_000).contains(&n) {
                return Err(CoreError::ExprError(format!(
                    "repeat count {n} out of bounds"
                )));
            }
            let out_bytes = s.len().saturating_mul(n as usize);
            if out_bytes > MAX_REPEAT_BYTES {
                return Err(CoreError::ExprError(format!(
                    "repeat output size {out_bytes} exceeds maximum {MAX_REPEAT_BYTES} bytes"
                )));
            }
            Ok(ExprValue::String(s.repeat(n as usize)))
        }
        "trim" => {
            if args.is_empty() || args.len() > 2 {
                return Err(CoreError::ExprError("trim() requires 1 or 2 args".into()));
            }
            let s = args[0].as_str()?;
            if args.len() == 2 {
                let cut: Vec<char> = args[1].as_str()?.chars().collect();
                Ok(ExprValue::String(
                    s.trim_matches(cut.as_slice()).to_string(),
                ))
            } else {
                Ok(ExprValue::String(s.trim().to_string()))
            }
        }
        "trimPrefix" => {
            check_arity(name, args, 2)?;
            let s = args[0].as_str()?;
            let p = args[1].as_str()?;
            Ok(ExprValue::String(
                s.strip_prefix(p).unwrap_or(s).to_string(),
            ))
        }
        "trimSuffix" => {
            check_arity(name, args, 2)?;
            let s = args[0].as_str()?;
            let p = args[1].as_str()?;
            Ok(ExprValue::String(
                s.strip_suffix(p).unwrap_or(s).to_string(),
            ))
        }
        "upper" => {
            check_arity(name, args, 1)?;
            Ok(ExprValue::String(args[0].as_str()?.to_uppercase()))
        }
        "lower" => {
            check_arity(name, args, 1)?;
            Ok(ExprValue::String(args[0].as_str()?.to_lowercase()))
        }
        "split" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(CoreError::ExprError("split() requires 2 or 3 args".into()));
            }
            let s = args[0].as_str()?;
            let sep = args[1].as_str()?;
            let parts: Vec<ExprValue> = if args.len() == 3 {
                let n = args[2].as_i64()?;
                if n < 0 {
                    s.split(sep)
                        .map(|p| ExprValue::String(p.to_string()))
                        .collect()
                } else {
                    s.splitn(n as usize, sep)
                        .map(|p| ExprValue::String(p.to_string()))
                        .collect()
                }
            } else {
                s.split(sep)
                    .map(|p| ExprValue::String(p.to_string()))
                    .collect()
            };
            Ok(ExprValue::Array(parts))
        }
        "splitAfter" => {
            check_arity(name, args, 2)?;
            let s = args[0].as_str()?;
            let sep = args[1].as_str()?;
            let parts: Vec<ExprValue> = s
                .split_inclusive(sep)
                .map(|p| ExprValue::String(p.to_string()))
                .collect();
            Ok(ExprValue::Array(parts))
        }
        "replace" => {
            check_arity(name, args, 3)?;
            let s = args[0].as_str()?;
            let old = args[1].as_str()?;
            let new = args[2].as_str()?;
            Ok(ExprValue::String(s.replace(old, new)))
        }
        "indexOf" => {
            check_arity(name, args, 2)?;
            let s = args[0].as_str()?;
            let sub = args[1].as_str()?;
            Ok(ExprValue::Int(
                s.find(sub).map(|idx| idx as i64).unwrap_or(-1),
            ))
        }
        "lastIndexOf" => {
            check_arity(name, args, 2)?;
            let s = args[0].as_str()?;
            let sub = args[1].as_str()?;
            Ok(ExprValue::Int(
                s.rfind(sub).map(|idx| idx as i64).unwrap_or(-1),
            ))
        }
        "hasPrefix" => {
            check_arity(name, args, 2)?;
            Ok(ExprValue::Bool(
                args[0].as_str()?.starts_with(args[1].as_str()?),
            ))
        }
        "hasSuffix" => {
            check_arity(name, args, 2)?;
            Ok(ExprValue::Bool(
                args[0].as_str()?.ends_with(args[1].as_str()?),
            ))
        }
        "contains" => {
            check_arity(name, args, 2)?;
            Ok(ExprValue::Bool(
                args[0].as_str()?.contains(args[1].as_str()?),
            ))
        }
        "concat" => {
            let mut out = Vec::new();
            for a in args {
                match a {
                    ExprValue::Array(items) => out.extend(items.iter().cloned()),
                    other => {
                        return Err(CoreError::ExprError(format!(
                            "concat() requires arrays, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(ExprValue::Array(out))
        }
        "flatten" => {
            check_arity(name, args, 1)?;
            let ExprValue::Array(items) = &args[0] else {
                return Err(CoreError::ExprError("flatten() requires array".into()));
            };
            let mut out = Vec::new();
            for it in items {
                match it {
                    ExprValue::Array(sub) => out.extend(sub.iter().cloned()),
                    other => out.push(other.clone()),
                }
            }
            Ok(ExprValue::Array(out))
        }
        "uniq" => {
            check_arity(name, args, 1)?;
            let ExprValue::Array(items) = &args[0] else {
                return Err(CoreError::ExprError("uniq() requires array".into()));
            };
            let mut out = Vec::new();
            for it in items {
                if !out.iter().any(|existing| values_equal(existing, it)) {
                    out.push(it.clone());
                }
            }
            Ok(ExprValue::Array(out))
        }
        "join" => {
            if args.is_empty() || args.len() > 2 {
                return Err(CoreError::ExprError("join() requires 1 or 2 args".into()));
            }
            let ExprValue::Array(items) = &args[0] else {
                return Err(CoreError::ExprError("join() requires array".into()));
            };
            let sep = if args.len() == 2 {
                args[1].as_str()?
            } else {
                ""
            };
            let strs: Result<Vec<&str>, CoreError> = items.iter().map(ExprValue::as_str).collect();
            Ok(ExprValue::String(strs?.join(sep)))
        }
        "sum" => {
            check_arity(name, args, 1)?;
            let ExprValue::Array(items) = &args[0] else {
                return Err(CoreError::ExprError("sum() requires array".into()));
            };
            let mut has_float = false;
            let mut int_acc: i64 = 0;
            let mut float_acc: f64 = 0.0;
            for it in items {
                match it {
                    ExprValue::Int(i) => {
                        int_acc = int_acc.saturating_add(*i);
                        float_acc += *i as f64;
                    }
                    ExprValue::Float(f) => {
                        has_float = true;
                        float_acc += *f;
                    }
                    other => {
                        return Err(CoreError::ExprError(format!(
                            "sum() unsupported element {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(if has_float {
                ExprValue::Float(float_acc)
            } else {
                ExprValue::Int(int_acc)
            })
        }
        "mean" => {
            check_arity(name, args, 1)?;
            let ExprValue::Array(items) = &args[0] else {
                return Err(CoreError::ExprError("mean() requires array".into()));
            };
            if items.is_empty() {
                return Ok(ExprValue::Float(0.0));
            }
            let mut sum = 0.0;
            for it in items {
                sum += it.as_f64()?;
            }
            Ok(ExprValue::Float(sum / items.len() as f64))
        }
        "first" => {
            check_arity(name, args, 1)?;
            let ExprValue::Array(items) = &args[0] else {
                return Err(CoreError::ExprError("first() requires array".into()));
            };
            Ok(items.first().cloned().unwrap_or(ExprValue::Nil))
        }
        "last" => {
            check_arity(name, args, 1)?;
            let ExprValue::Array(items) = &args[0] else {
                return Err(CoreError::ExprError("last() requires array".into()));
            };
            Ok(items.last().cloned().unwrap_or(ExprValue::Nil))
        }
        "take" => {
            check_arity(name, args, 2)?;
            let ExprValue::Array(items) = &args[0] else {
                return Err(CoreError::ExprError("take() requires array".into()));
            };
            let n = args[1].as_i64()?.max(0) as usize;
            Ok(ExprValue::Array(items.iter().take(n).cloned().collect()))
        }
        "reverse" => {
            check_arity(name, args, 1)?;
            let ExprValue::Array(items) = &args[0] else {
                return Err(CoreError::ExprError("reverse() requires array".into()));
            };
            let mut out = items.clone();
            out.reverse();
            Ok(ExprValue::Array(out))
        }
        "sort" => {
            if args.is_empty() || args.len() > 2 {
                return Err(CoreError::ExprError("sort() requires 1 or 2 args".into()));
            }
            let ExprValue::Array(items) = &args[0] else {
                return Err(CoreError::ExprError("sort() requires array".into()));
            };
            let desc = if args.len() == 2 {
                args[1].as_str()? == "desc"
            } else {
                false
            };
            let mut out = items.clone();
            out.sort_by(|a, b| {
                let cmp = if eval_cmp(CmpOp::Lt, a, b).unwrap_or(false) {
                    std::cmp::Ordering::Less
                } else if values_equal(a, b) {
                    std::cmp::Ordering::Equal
                } else {
                    std::cmp::Ordering::Greater
                };
                if desc { cmp.reverse() } else { cmp }
            });
            Ok(ExprValue::Array(out))
        }
        "keys" => {
            check_arity(name, args, 1)?;
            let ExprValue::Map(m) = &args[0] else {
                return Err(CoreError::ExprError("keys() requires map".into()));
            };
            Ok(ExprValue::Array(
                m.keys().cloned().map(ExprValue::String).collect(),
            ))
        }
        "values" => {
            check_arity(name, args, 1)?;
            let ExprValue::Map(m) = &args[0] else {
                return Err(CoreError::ExprError("values() requires map".into()));
            };
            Ok(ExprValue::Array(m.values().cloned().collect()))
        }
        "type" => {
            check_arity(name, args, 1)?;
            Ok(ExprValue::String(args[0].type_name().to_string()))
        }
        "int" => {
            check_arity(name, args, 1)?;
            let v = match &args[0] {
                ExprValue::Int(i) => *i,
                ExprValue::Float(f) => *f as i64,
                ExprValue::String(s) => s
                    .trim()
                    .parse::<i64>()
                    .map_err(|e| CoreError::ExprError(format!("int('{s}') failed: {e}")))?,
                ExprValue::Bool(b) => i64::from(*b),
                other => {
                    return Err(CoreError::ExprError(format!(
                        "cannot convert {} to int",
                        other.type_name()
                    )));
                }
            };
            Ok(ExprValue::Int(v))
        }
        "float" => {
            check_arity(name, args, 1)?;
            let v = match &args[0] {
                ExprValue::Float(f) => *f,
                ExprValue::Int(i) => *i as f64,
                ExprValue::String(s) => s
                    .trim()
                    .parse::<f64>()
                    .map_err(|e| CoreError::ExprError(format!("float('{s}') failed: {e}")))?,
                other => {
                    return Err(CoreError::ExprError(format!(
                        "cannot convert {} to float",
                        other.type_name()
                    )));
                }
            };
            Ok(ExprValue::Float(v))
        }
        "string" => {
            check_arity(name, args, 1)?;
            Ok(ExprValue::String(expr_value_to_string(&args[0])))
        }
        "toJSON" => {
            check_arity(name, args, 1)?;
            let j = expr_to_json(&args[0]);
            serde_json::to_string_pretty(&j)
                .map(ExprValue::String)
                .map_err(|e| CoreError::ExprError(e.to_string()))
        }
        "fromJSON" => {
            check_arity(name, args, 1)?;
            let j: serde_json::Value = serde_json::from_str(args[0].as_str()?)
                .map_err(|e| CoreError::ExprError(format!("fromJSON failed: {e}")))?;
            Ok(json_to_expr(&j))
        }
        "toBase64" => {
            check_arity(name, args, 1)?;
            Ok(ExprValue::String(
                base64::engine::general_purpose::STANDARD.encode(args[0].as_str()?.as_bytes()),
            ))
        }
        "fromBase64" => {
            check_arity(name, args, 1)?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(args[0].as_str()?.as_bytes())
                .map_err(|e| CoreError::ExprError(format!("fromBase64 failed: {e}")))?;
            Ok(ExprValue::String(String::from_utf8(bytes).map_err(
                |e| CoreError::ExprError(format!("fromBase64 UTF-8 error: {e}")),
            )?))
        }
        "get" => {
            check_arity(name, args, 2)?;
            index_value(&args[0], &args[1], true)
        }
        "max" => {
            if args.is_empty() {
                return Err(CoreError::ExprError("max() requires at least 1 arg".into()));
            }
            let slice = if args.len() == 1
                && let ExprValue::Array(items) = &args[0]
            {
                items.as_slice()
            } else {
                args
            };
            let mut best = slice
                .first()
                .ok_or_else(|| CoreError::ExprError("max() of empty sequence".into()))?;
            for item in &slice[1..] {
                if eval_cmp(CmpOp::Gt, item, best)? {
                    best = item;
                }
            }
            Ok(best.clone())
        }
        "min" => {
            if args.is_empty() {
                return Err(CoreError::ExprError("min() requires at least 1 arg".into()));
            }
            let slice = if args.len() == 1
                && let ExprValue::Array(items) = &args[0]
            {
                items.as_slice()
            } else {
                args
            };
            let mut best = slice
                .first()
                .ok_or_else(|| CoreError::ExprError("min() of empty sequence".into()))?;
            for item in &slice[1..] {
                if eval_cmp(CmpOp::Lt, item, best)? {
                    best = item;
                }
            }
            Ok(best.clone())
        }
        "abs" => {
            check_arity(name, args, 1)?;
            match &args[0] {
                ExprValue::Int(i) => Ok(ExprValue::Int(i.wrapping_abs())),
                ExprValue::Float(f) => Ok(ExprValue::Float(f.abs())),
                other => Err(CoreError::ExprError(format!(
                    "abs() unsupported for {}",
                    other.type_name()
                ))),
            }
        }
        "ceil" => {
            check_arity(name, args, 1)?;
            Ok(ExprValue::Float(args[0].as_f64()?.ceil()))
        }
        "floor" => {
            check_arity(name, args, 1)?;
            Ok(ExprValue::Float(args[0].as_f64()?.floor()))
        }
        "round" => {
            check_arity(name, args, 1)?;
            Ok(ExprValue::Float(args[0].as_f64()?.round()))
        }
        "now" => {
            check_arity(name, args, 0)?;
            Ok(ExprValue::DateTime(Timestamp::now().as_second()))
        }
        "duration" => {
            check_arity(name, args, 1)?;
            let dur = crate::config::parse_go_duration(args[0].as_str()?)?;
            Ok(ExprValue::Duration(dur.as_nanos() as i64))
        }
        "date" => {
            check_arity(name, args, 1)?;
            let s = args[0].as_str()?;
            if let Ok(ts) = s.parse::<Timestamp>() {
                return Ok(ExprValue::DateTime(ts.as_second()));
            }
            if let Ok(dt) = s.parse::<jiff::civil::DateTime>() {
                let zdt = dt
                    .to_zoned(TimeZone::UTC)
                    .map_err(|e| CoreError::ExprError(e.to_string()))?;
                return Ok(ExprValue::DateTime(zdt.timestamp().as_second()));
            }
            if let Ok(d) = s.parse::<jiff::civil::Date>() {
                let zdt = d
                    .at(0, 0, 0, 0)
                    .to_zoned(TimeZone::UTC)
                    .map_err(|e| CoreError::ExprError(e.to_string()))?;
                return Ok(ExprValue::DateTime(zdt.timestamp().as_second()));
            }
            Err(CoreError::ExprError(format!("cannot parse date '{s}'")))
        }
        _ => Err(CoreError::ExprError(format!(
            "unknown expr function '{name}'"
        ))),
    }
}

#[inline(never)]
fn eval_higher_order(
    name: &str,
    items: &[ExprValue],
    pred: &ExprNode,
    env: &dyn ExprEnv,
    scopes: &mut Vec<(String, ExprValue)>,
    depth: usize,
) -> Result<ExprValue, CoreError> {
    let is_reverse = matches!(name, "findLast" | "findLastIndex");
    let mut matched = 0usize;
    let mut collected = if matches!(name, "filter" | "map") {
        Vec::with_capacity(if name == "map" { items.len() } else { 0 })
    } else {
        Vec::new()
    };

    for step in 0..items.len() {
        let idx = if is_reverse {
            items.len() - 1 - step
        } else {
            step
        };
        let item = &items[idx];
        let ctx = PointerCtx {
            elem: item.clone(),
            index: idx as i64,
        };
        let val = eval_node(pred, env, scopes, Some(&ctx), depth)?;
        if name == "map" {
            collected.push(val);
            continue;
        }
        let ok = val.as_bool()?;
        match name {
            "all" if !ok => return Ok(ExprValue::Bool(false)),
            "none" if ok => return Ok(ExprValue::Bool(false)),
            "any" if ok => return Ok(ExprValue::Bool(true)),
            "one" if ok => {
                matched += 1;
                if matched > 1 {
                    return Ok(ExprValue::Bool(false));
                }
            }
            "filter" if ok => collected.push(item.clone()),
            "find" | "findLast" if ok => return Ok(item.clone()),
            "findIndex" | "findLastIndex" if ok => return Ok(ExprValue::Int(idx as i64)),
            "count" if ok => matched += 1,
            _ => {}
        }
    }

    match name {
        "all" | "none" => Ok(ExprValue::Bool(true)),
        "any" => Ok(ExprValue::Bool(false)),
        "one" => Ok(ExprValue::Bool(matched == 1)),
        "filter" | "map" => Ok(ExprValue::Array(collected)),
        "find" | "findLast" => Ok(ExprValue::Nil),
        "findIndex" | "findLastIndex" => Ok(ExprValue::Int(-1)),
        "count" => Ok(ExprValue::Int(matched as i64)),
        _ => unreachable!(),
    }
}

fn check_arity(name: &str, args: &[ExprValue], expected: usize) -> Result<(), CoreError> {
    if args.len() != expected {
        return Err(CoreError::ExprError(format!(
            "{name}() expected {expected} arguments, got {}",
            args.len()
        )));
    }
    Ok(())
}

fn expr_value_to_string(v: &ExprValue) -> String {
    match v {
        ExprValue::String(s) => s.clone(),
        ExprValue::Int(i) => i.to_string(),
        ExprValue::Float(f) => f.to_string(),
        ExprValue::Bool(b) => b.to_string(),
        ExprValue::Nil => "<nil>".to_string(),
        ExprValue::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
        ExprValue::DateTime(ts) => Timestamp::from_second(*ts)
            .map(|t| t.to_string())
            .unwrap_or_else(|_| ts.to_string()),
        ExprValue::Duration(ns) => format!("{ns}ns"),
        ExprValue::Array(_) | ExprValue::Map(_) => expr_to_json(v).to_string(),
    }
}

fn expr_to_json(v: &ExprValue) -> serde_json::Value {
    match v {
        ExprValue::Nil => serde_json::Value::Null,
        ExprValue::Bool(b) => serde_json::Value::Bool(*b),
        ExprValue::Int(i) => serde_json::Value::Number((*i).into()),
        ExprValue::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        ExprValue::String(s) => serde_json::Value::String(s.clone()),
        ExprValue::Bytes(b) => {
            serde_json::Value::String(base64::engine::general_purpose::STANDARD.encode(b))
        }
        ExprValue::Array(arr) => serde_json::Value::Array(arr.iter().map(expr_to_json).collect()),
        ExprValue::Map(m) => {
            let mut obj = serde_json::Map::new();
            for (k, val) in m {
                obj.insert(k.clone(), expr_to_json(val));
            }
            serde_json::Value::Object(obj)
        }
        ExprValue::DateTime(ts) => serde_json::Value::Number((*ts).into()),
        ExprValue::Duration(ns) => serde_json::Value::Number((*ns).into()),
    }
}

fn json_to_expr(v: &serde_json::Value) -> ExprValue {
    match v {
        serde_json::Value::Null => ExprValue::Nil,
        serde_json::Value::Bool(b) => ExprValue::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                ExprValue::Int(i)
            } else if let Some(f) = n.as_f64() {
                ExprValue::Float(f)
            } else {
                ExprValue::Nil
            }
        }
        serde_json::Value::String(s) => ExprValue::String(s.clone()),
        serde_json::Value::Array(arr) => ExprValue::Array(arr.iter().map(json_to_expr).collect()),
        serde_json::Value::Object(obj) => {
            let mut map = BTreeMap::new();
            for (k, val) in obj {
                map.insert(k.clone(), json_to_expr(val));
            }
            ExprValue::Map(map)
        }
    }
}

/// Convenience helper checking whether a candidate string matches a known peer set.
pub fn peer_set_lookup<'a>(peers: &'a HashSet<String>) -> impl Fn(&str) -> bool + 'a {
    move |s: &str| peers.contains(s)
}

impl fmt::Display for RouteTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.thread {
            Some(t) => write!(f, "{}:{}", self.peer, t),
            None => f.write_str(&self.peer),
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn matches_go_test_message_expr_all_8_cases() {
        let msg = EnvMessage {
            mentioned: true,
            silent: false,
            from_scheduled: true,
            pinned: false,
            id: 100,
            from_id: 200,
            date: 1_684_651_590,
            message: "Hello World".into(),
            media: EnvMessageMedia {
                size: 10_240,
                name: "foo.zip".into(),
                dc: 3,
            },
            views: 200,
            forwards: 100,
        };
        let env = msg.to_expr_value();

        let cases = [
            ("Mentioned && ID==100 && Date>1684650000", true),
            ("Mentioned || ID<1000 || Views>100", true),
            (r#"Media.Name matches ".*\\.zip""#, true),
            (r#"Media.Name endsWith ".zip""#, true),
            (r#"Media.Name matches "foo*" && Media.DC==3"#, true),
            (r#"Media.Name contains "foo""#, true),
            ("Media.Size > 5*1024", true),
            ("Media.Size > 20*1024 || Media.DC==2 || Silent", false),
        ];

        for (expr, want) in cases {
            assert_eq!(
                ExprEvaluator::eval_bool(expr, &env).expect(expr),
                want,
                "failed case: {expr}"
            );
        }
    }

    #[test]
    fn matches_go_test_fields_getter_and_tdl_envs() {
        let schema = FieldSchemaNode::Struct(vec![
            (
                "F1",
                FieldSchemaNode::Leaf {
                    go_type: "int",
                    comment: "f1 comment",
                },
            ),
            (
                "F2",
                FieldSchemaNode::Leaf {
                    go_type: "int8",
                    comment: "f2 comment",
                },
            ),
            (
                "F3",
                FieldSchemaNode::Leaf {
                    go_type: "string",
                    comment: "f3 comment",
                },
            ),
            (
                "F4",
                FieldSchemaNode::Struct(vec![
                    (
                        "F5",
                        FieldSchemaNode::Leaf {
                            go_type: "uint8",
                            comment: "f5 comment",
                        },
                    ),
                    (
                        "F6",
                        FieldSchemaNode::Leaf {
                            go_type: "uint16",
                            comment: "f6 comment",
                        },
                    ),
                    (
                        "F7",
                        FieldSchemaNode::Struct(vec![
                            (
                                "F8",
                                FieldSchemaNode::Leaf {
                                    go_type: "string",
                                    comment: "f8 comment",
                                },
                            ),
                            (
                                "F9",
                                FieldSchemaNode::Leaf {
                                    go_type: "map[string]string",
                                    comment: "f9 comment",
                                },
                            ),
                            (
                                "F10",
                                FieldSchemaNode::Slice(Box::new(FieldSchemaNode::Leaf {
                                    go_type: "bool",
                                    comment: "f10 comment",
                                })),
                            ),
                            (
                                "F11",
                                FieldSchemaNode::Slice(Box::new(FieldSchemaNode::Leaf {
                                    go_type: "float32",
                                    comment: "f11 comment",
                                })),
                            ),
                            (
                                "F12",
                                FieldSchemaNode::Slice(Box::new(FieldSchemaNode::Struct(vec![(
                                    "F13",
                                    FieldSchemaNode::Leaf {
                                        go_type: "int",
                                        comment: "f13 comment",
                                    },
                                )]))),
                            ),
                        ]),
                    ),
                ]),
            ),
        ]);

        let expected = "\
F1: int # f1 comment
F2: int8 # f2 comment
F3: string # f3 comment
F4.F5: uint8 # f5 comment
F4.F6: uint16 # f6 comment
F4.F7.F8: string # f8 comment
F4.F7.F9: map[string]string # f9 comment
F4.F7.F10[]: bool # f10 comment
F4.F7.F11[]: float32 # f11 comment
F4.F7.F12[].F13: int # f13 comment
";
        let got = FieldsIntrospector::format_fields(&FieldsIntrospector::walk_schema(&schema));
        assert_eq!(got, expected);

        let chat_fields = FieldsIntrospector::format_fields(&FieldsIntrospector::fields_for(
            ExprEnvKind::ChatDialog,
        ));
        assert!(chat_fields.contains("Topics[].ID: int # ID of topic"));
        assert!(chat_fields.contains("Topics[].Title: string # Title of topic"));
    }

    #[test]
    fn matches_tdl_doc_examples_routing_captions_and_operators() {
        let dialog = ChatDialog {
            id: 42,
            dialog_type: "channel".into(),
            visible_name: "Telegram News".into(),
            username: "telegram".into(),
            topics: vec![ChatTopic {
                id: 1,
                title: "General".into(),
            }],
        }
        .to_expr_value();
        assert!(
            ExprEvaluator::eval_bool(
                "Type contains 'channel' && VisibleName contains 'Telegram'",
                &dialog
            )
            .expect("chat")
        );
        assert!(ExprEvaluator::eval_bool("len(Topics) > 0", &dialog).expect("topics"));

        let up_env = UploadEnv {
            file_path: "/tmp/clip.mp4".into(),
            file_name: "clip".into(),
            file_ext: ".mp4".into(),
            thumb_path: String::new(),
            mime: "video/mp4".into(),
        }
        .to_expr_value();

        assert_eq!(
            ExprEvaluator::eval_route_target(
                r#"MIME contains "video" ? "CHAT1" : { Peer: "CHAT2", Thread: 4 }"#,
                &up_env
            )
            .expect("route 1"),
            RouteTarget {
                peer: "CHAT1".into(),
                thread: None,
            }
        );

        let other_up = UploadEnv {
            mime: "application/pdf".into(),
            file_name: "doc".into(),
            ..UploadEnv::default()
        }
        .to_expr_value();
        assert_eq!(
            ExprEvaluator::eval_route_target(
                r#"MIME contains "video" ? "CHAT1" : { peer: "CHAT2", thread: "4" }"#,
                &other_up
            )
            .expect("weak decode route"),
            RouteTarget {
                peer: "CHAT2".into(),
                thread: Some(4),
            }
        );

        assert_eq!(
            ExprEvaluator::eval_string(r#"repeat(FileName, 2) + " - " + `raw`"#, &other_up)
                .expect("caption"),
            "docdoc - raw"
        );

        // Precedence, chained comparison, not in, pipe, let, if/else, ??, negative index, higher-order
        assert!(
            ExprEvaluator::eval_bool(
                "let x = 5; 1 < x < 10 && x not in [1, 2, 3] && (nil ?? 7) == 7",
                &ExprValue::Nil
            )
            .expect("ops")
        );
        assert_eq!(
            ExprEvaluator::eval(
                r#"([1, 2, 3, 4] | filter(# % 2 == 0) | map(# * 10))[-1]"#,
                &ExprValue::Nil
            )
            .expect("pipe + neg idx"),
            ExprValue::Int(40)
        );
        assert_eq!(
            ExprEvaluator::eval("if 2 ** 3 == 8 { 1..3 } else { [] }", &ExprValue::Nil)
                .expect("if + pow + range"),
            ExprValue::Array(vec![
                ExprValue::Int(1),
                ExprValue::Int(2),
                ExprValue::Int(3),
            ])
        );

        // Builtins parity sweep
        assert!(
            ExprEvaluator::eval_bool(
                r#"
                "abc" not contains "z"
                && "abc" not startsWith "z"
                && "abc" not endsWith "z"
                && "abc" not matches "^z"
                && trim("  hi  ") == "hi"
                && trimPrefix("foobar", "foo") == "bar"
                && trimSuffix("foobar", "bar") == "foo"
                && upper("ab") == "AB" && lower("AB") == "ab"
                && split("a,b,c", ",") == ["a", "b", "c"]
                && replace("aba", "a", "x") == "xbx"
                && indexOf("hello", "ll") == 2 && lastIndexOf("hello", "l") == 3
                && hasPrefix("hello", "he") && hasSuffix("hello", "lo")
                && contains("hello", "ell")
                && all([2, 4, 6], # % 2 == 0)
                && none([1, 3, 5], # % 2 == 0)
                && any([1, 2, 3], # == 2)
                && one([1, 2, 3], # == 2)
                && find([1, 2, 3, 4], # > 2) == 3
                && findIndex([1, 2, 3], # == 2) == 1
                && findLast([1, 2, 3, 4], # % 2 == 0) == 4
                && findLastIndex([1, 2, 3, 2], # == 2) == 3
                && count([1, 2, 3, 4], # > 2) == 2
                && concat([1], [2, 3]) == [1, 2, 3]
                && flatten([[1, 2], [3]]) == [1, 2, 3]
                && uniq([1, 1, 2]) == [1, 2]
                && join(["a", "b"], "-") == "a-b"
                && sum([1, 2, 3]) == 6
                && mean([2, 4]) == 3.0
                && first([9, 8]) == 9 && last([9, 8]) == 8
                && take([1, 2, 3], 2) == [1, 2]
                && reverse([1, 2]) == [2, 1]
                && sort([3, 1, 2]) == [1, 2, 3]
                && keys({a: 1}) == ["a"] && values({a: 1}) == [1]
                && type(42) == "int" && int("42") == 42 && string(42) == "42"
                && fromJSON(toJSON({k: "v"})).k == "v"
                && fromBase64(toBase64("tdl")) == "tdl"
                && get([10, 20], 1) == 20
                && max(1, 5, 3) == 5 && min(1, 5, 3) == 1
                && abs(-7) == 7 && ceil(1.2) == 2.0 && floor(1.8) == 1.0 && round(1.6) == 2.0
                && date("2024-01-02").Year() == 2024
                && duration("5m").Minutes() == 5.0
                && ("" ?: "fallback") == "fallback"
                && (nil?.Missing ?? "safe") == "safe"
                && "abcdef"[1:4] == "bcd"
                "#,
                &ExprValue::Nil
            )
            .expect("builtins sweep")
        );
    }

    #[test]
    fn resolves_expr_inputs_in_file_peer_expr_order() {
        let tmp = tempdir().expect("tempdir");
        let file_path = tmp.path().join("router.txt");
        fs::write(&file_path, r#"{ Peer: "SAVED", Thread: 9 }"#).expect("write");

        let peers = HashSet::from(["my_channel".to_string()]);
        let is_peer = peer_set_lookup(&peers);

        assert_eq!(
            resolve_expr_input("", ExprInputMode::Destination, &is_peer).expect("empty dest"),
            Some(r#""""#.to_string())
        );
        assert_eq!(
            resolve_expr_input("", ExprInputMode::Edit, &is_peer).expect("empty edit"),
            None
        );
        assert_eq!(
            resolve_expr_input(
                file_path.to_str().expect("utf8"),
                ExprInputMode::Destination,
                &is_peer
            )
            .expect("file"),
            Some(r#"{ Peer: "SAVED", Thread: 9 }"#.to_string())
        );
        assert_eq!(
            resolve_expr_input("my_channel", ExprInputMode::Destination, &is_peer).expect("peer"),
            Some(r#""my_channel""#.to_string())
        );
        assert_eq!(
            resolve_expr_input(
                r#"Message.ID > 10 ? "A" : "B""#,
                ExprInputMode::Destination,
                &is_peer
            )
            .expect("raw expr"),
            Some(r#"Message.ID > 10 ? "A" : "B""#.to_string())
        );
    }

    #[test]
    fn hardening_overflows_depth_limits_and_go_parity_fixes() {
        // 1. BinaryOp::Pow large u32/i64 exponents yield +Inf (no i32 wrap)
        let p = ExprEvaluator::eval("2 ** 4294967295", &ExprValue::Nil).expect("pow large");
        assert!(matches!(p, ExprValue::Float(f) if f.is_infinite() && f.is_sign_positive()));
        let p_neg = ExprEvaluator::eval("2 ** -1", &ExprValue::Nil).expect("pow neg");
        assert_eq!(p_neg, ExprValue::Float(0.5));

        // 2. BinaryOp::Mod i64::MIN % -1 -> 0 (no overflow panic); % 0 -> Err
        let mod_min = ExprEvaluator::eval("(-9223372036854775807 - 1) % -1", &ExprValue::Nil)
            .expect("i64::MIN % -1");
        assert_eq!(mod_min, ExprValue::Int(0));
        assert!(ExprEvaluator::eval("1 % 0", &ExprValue::Nil).is_err());

        // 3. BinaryOp::Range overflow -> Err without panic
        assert!(ExprEvaluator::eval("-10..9223372036854775807", &ExprValue::Nil).is_err());

        // 4. DateTime - DateTime overflow -> Err without panic
        let dt_env = ExprValue::Map(BTreeMap::from([
            ("a".into(), ExprValue::DateTime(i64::MAX)),
            ("b".into(), ExprValue::DateTime(-1)),
        ]));
        assert!(ExprEvaluator::eval("a - b", &dt_env).is_err());

        // 5. Parser and evaluator recursion depth bounds
        let deep_parens = format!("{}1{}", "(".repeat(5000), ")".repeat(5000));
        assert!(ExprEvaluator::compile(&deep_parens).is_err());
        let deep_not = format!("{}true", "!".repeat(500));
        assert!(ExprEvaluator::compile(&deep_not).is_err());
        let deep_if = format!(
            "{}if true {{ 1 }} else {{ 2 }}",
            "if true { 1 } else ".repeat(500)
        );
        assert!(ExprEvaluator::compile(&deep_if).is_err());

        let mut deep_ast = ExprNode::Literal(ExprValue::Int(1));
        for _ in 0..200 {
            deep_ast = ExprNode::Unary {
                op: UnaryOp::Pos,
                expr: Box::new(deep_ast),
            };
        }
        let mut scopes = Vec::new();
        assert!(eval_node(&deep_ast, &ExprValue::Nil, &mut scopes, None, 0).is_err());

        // 6. Pipe precedence with binary ops and chained pipes
        assert_eq!(
            ExprEvaluator::eval(r#""hello" | upper() + "!""#, &ExprValue::Nil).expect("pipe + add"),
            ExprValue::String("HELLO!".to_string())
        );
        assert_eq!(
            ExprEvaluator::eval(r#""a,b,c" | split(",") | len"#, &ExprValue::Nil)
                .expect("chained pipe"),
            ExprValue::Int(3)
        );
        assert_eq!(
            ExprEvaluator::eval(r#""a,b,c" | split(",") | len + 1"#, &ExprValue::Nil)
                .expect("chained pipe + add"),
            ExprValue::Int(4)
        );

        // 7. String[Int] indexing rejected
        assert!(ExprEvaluator::eval(r#""你好"[0]"#, &ExprValue::Nil).is_err());
        assert!(ExprEvaluator::eval(r#"get("你好", 0)"#, &ExprValue::Nil).is_err());

        // 8. Coalesce ?? mixing rejected without parentheses
        assert!(ExprEvaluator::compile("nil ?? 1 + 2").is_err());
        assert!(ExprEvaluator::compile("nil ?? 1 == 1").is_err());
        assert_eq!(
            ExprEvaluator::eval("(nil ?? 1) + 2", &ExprValue::Nil).expect("paren coalesce"),
            ExprValue::Int(3)
        );
        assert_eq!(
            ExprEvaluator::eval("nil ?? (1 + 2)", &ExprValue::Nil).expect("rhs paren coalesce"),
            ExprValue::Int(3)
        );
        assert_eq!(
            ExprEvaluator::eval("nil ?? nil ?? 5", &ExprValue::Nil).expect("chained coalesce"),
            ExprValue::Int(5)
        );
    }

    #[test]
    fn stack_safety_on_2mib_thread_for_deep_expressions() {
        let handle = std::thread::Builder::new()
            .name("expr-2mib-stack".into())
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                // 1. Nested higher-order calls (`all([1], ...)`)
                for depth in [41usize, 50, 62, 63, 64, 65] {
                    let mut s = "# == 1".to_string();
                    for _ in 0..depth {
                        s = format!("all([1], {s})");
                    }
                    let res = ExprEvaluator::eval(&s, &ExprValue::Nil);
                    if depth <= 62 {
                        assert_eq!(
                            res.expect("all within depth"),
                            ExprValue::Bool(true),
                            "all depth={depth}"
                        );
                    } else {
                        assert!(res.is_err(), "all depth={depth} should hit depth limit");
                    }
                }

                // 2. Nested regular builtin calls (`upper(...)`)
                for depth in [41usize, 50, 62, 63, 64, 65] {
                    let mut s = "\"a\"".to_string();
                    for _ in 0..depth {
                        s = format!("upper({s})");
                    }
                    let res = ExprEvaluator::eval(&s, &ExprValue::Nil);
                    if depth <= 63 {
                        assert_eq!(
                            res.expect("upper within depth"),
                            ExprValue::String("A".to_string()),
                            "upper depth={depth}"
                        );
                    } else {
                        assert!(res.is_err(), "upper depth={depth} should hit depth limit");
                    }
                }

                // 3. Nested binary addition (`1 + 1 + ...` and `(1 + (1 + ...))`)
                for depth in [41usize, 50, 62, 63, 64, 65] {
                    let mut s = "1".to_string();
                    for _ in 0..depth {
                        s = format!("1 + {s}");
                    }
                    let res = ExprEvaluator::eval(&s, &ExprValue::Nil);
                    if depth <= 63 {
                        assert_eq!(
                            res.expect("add within depth"),
                            ExprValue::Int((depth + 1) as i64),
                            "add depth={depth}"
                        );
                    } else {
                        assert!(res.is_err(), "add depth={depth} should hit depth limit");
                    }

                    let mut ps = "1".to_string();
                    for _ in 0..depth {
                        ps = format!("(1 + {ps})");
                    }
                    let pres = ExprEvaluator::eval(&ps, &ExprValue::Nil);
                    assert!(
                        pres.is_err(),
                        "parenthesized add depth={depth} exceeds parser depth cleanly"
                    );
                }

                // 4. Nested `let` bindings
                for depth in [41usize, 50, 62, 63, 64, 65] {
                    let mut s = "x".to_string();
                    for _ in 0..depth {
                        s = format!("let x = 1; {s}");
                    }
                    let res = ExprEvaluator::eval(&s, &ExprValue::Nil);
                    if depth <= 63 {
                        assert_eq!(
                            res.expect("let within depth"),
                            ExprValue::Int(1),
                            "let depth={depth}"
                        );
                    } else {
                        assert!(res.is_err(), "let depth={depth} should hit depth limit");
                    }
                }

                // 5. Nested `if true { ... } else { ... }` (source & direct AST up to depth 65)
                for depth in [31usize, 41, 50, 62, 63, 64, 65] {
                    let mut s = "1".to_string();
                    for _ in 0..depth {
                        s = format!("if true {{ {s} }} else {{ 0 }}");
                    }
                    let res = ExprEvaluator::eval(&s, &ExprValue::Nil);
                    if depth <= 31 {
                        assert_eq!(
                            res.expect("if within parser depth"),
                            ExprValue::Int(1),
                            "if depth={depth}"
                        );
                    } else {
                        assert!(res.is_err(), "if depth={depth} should hit depth limit");
                    }

                    let mut ast = ExprNode::Literal(ExprValue::Int(1));
                    for _ in 0..depth {
                        ast = ExprNode::Conditional {
                            cond: Box::new(ExprNode::Literal(ExprValue::Bool(true))),
                            then_branch: Box::new(ast),
                            else_branch: Box::new(ExprNode::Literal(ExprValue::Int(0))),
                        };
                    }
                    let mut scopes = Vec::new();
                    let ast_res = eval_node(&ast, &ExprValue::Nil, &mut scopes, None, 0);
                    if depth < MAX_EXPR_DEPTH {
                        assert_eq!(
                            ast_res.expect("if AST within depth"),
                            ExprValue::Int(1),
                            "if AST depth={depth}"
                        );
                    } else {
                        assert!(
                            ast_res.is_err(),
                            "if AST depth={depth} should hit eval depth limit"
                        );
                    }
                }
            })
            .expect("spawn 2mib thread");
        handle
            .join()
            .expect("2mib thread should not panic or abort");
    }

    #[test]
    fn iterative_drop_on_2mib_thread_for_deep_left_chains() {
        let handle = std::thread::Builder::new()
            .name("expr-2mib-drop".into())
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let mut pipe_src = "\"a\"".to_string();
                for _ in 0..20_000 {
                    pipe_src.push_str(" | upper()");
                }
                let compiled_pipe = ExprEvaluator::compile(&pipe_src).expect("compile pipe chain");
                drop(compiled_pipe);
                assert!(
                    ExprEvaluator::eval(&pipe_src, &ExprValue::Nil).is_err(),
                    "pipe chain should hit eval depth limit and drop cleanly"
                );

                let mut add_src = "1".to_string();
                for _ in 0..30_000 {
                    add_src.push_str(" + 1");
                }
                let compiled_add = ExprEvaluator::compile(&add_src).expect("compile add chain");
                drop(compiled_add);
                assert!(
                    ExprEvaluator::eval(&add_src, &ExprValue::Nil).is_err(),
                    "add chain should hit eval depth limit and drop cleanly"
                );

                let mut member_src = "m".to_string();
                for _ in 0..30_000 {
                    member_src.push_str(".a");
                }
                let compiled_member =
                    ExprEvaluator::compile(&member_src).expect("compile member chain");
                drop(compiled_member);
                assert!(
                    ExprEvaluator::eval(&member_src, &ExprValue::Nil).is_err(),
                    "member chain should hit eval depth limit and drop cleanly"
                );

                let mut index_src = "arr".to_string();
                for _ in 0..30_000 {
                    index_src.push_str("[0]");
                }
                let compiled_index =
                    ExprEvaluator::compile(&index_src).expect("compile index chain");
                drop(compiled_index);
                assert!(
                    ExprEvaluator::eval(&index_src, &ExprValue::Nil).is_err(),
                    "index chain should hit eval depth limit and drop cleanly"
                );

                let mut slice_src = "[1,2,3]".to_string();
                for _ in 0..30_000 {
                    slice_src.push_str("[0:]");
                }
                let compiled_slice =
                    ExprEvaluator::compile(&slice_src).expect("compile slice chain");
                drop(compiled_slice);
                assert!(
                    ExprEvaluator::eval(&slice_src, &ExprValue::Nil).is_err(),
                    "slice chain should hit eval depth limit and drop cleanly"
                );

                let mut method_src = "d".to_string();
                for _ in 0..30_000 {
                    method_src.push_str(".Year()");
                }
                let compiled_method =
                    ExprEvaluator::compile(&method_src).expect("compile method chain");
                drop(compiled_method);
                assert!(
                    ExprEvaluator::eval(&method_src, &ExprValue::Nil).is_err(),
                    "method chain should hit eval depth limit and drop cleanly"
                );

                // Also verify iterative Drop on remaining non-leaf ExprNode variants directly.
                let mut let_ast = ExprNode::Literal(ExprValue::Int(1));
                let mut cond_ast = ExprNode::Literal(ExprValue::Int(1));
                let mut elvis_ast = ExprNode::Literal(ExprValue::Int(1));
                let mut unary_ast = ExprNode::Literal(ExprValue::Int(1));
                let mut array_ast = ExprNode::Literal(ExprValue::Int(1));
                let mut map_ast = ExprNode::Literal(ExprValue::Int(1));
                let mut cmp_ast = ExprNode::Literal(ExprValue::Int(1));
                for _ in 0..20_000 {
                    let_ast = ExprNode::Let {
                        name: "x".into(),
                        value: Box::new(ExprNode::Literal(ExprValue::Int(0))),
                        body: Box::new(let_ast),
                    };
                    cond_ast = ExprNode::Conditional {
                        cond: Box::new(ExprNode::Literal(ExprValue::Bool(true))),
                        then_branch: Box::new(cond_ast),
                        else_branch: Box::new(ExprNode::Pointer),
                    };
                    elvis_ast = ExprNode::Elvis {
                        left: Box::new(elvis_ast),
                        fallback: Box::new(ExprNode::PointerIndex),
                    };
                    unary_ast = ExprNode::Unary {
                        op: UnaryOp::Neg,
                        expr: Box::new(unary_ast),
                    };
                    array_ast = ExprNode::Array(vec![array_ast]);
                    map_ast = ExprNode::Map(vec![(ExprNode::PointerField("k".into()), map_ast)]);
                    cmp_ast = ExprNode::ChainedCmp {
                        terms: vec![cmp_ast, ExprNode::Ident("y".into())],
                        ops: vec![CmpOp::Lt],
                    };
                }
                drop((
                    let_ast, cond_ast, elvis_ast, unary_ast, array_ast, map_ast, cmp_ast,
                ));
            })
            .expect("spawn 2mib drop thread");
        handle
            .join()
            .expect("2mib drop thread should not panic or abort");
    }

    #[test]
    fn repeat_caps_total_output_bytes() {
        let env = ExprValue::Map(BTreeMap::from([(
            "Big".into(),
            ExprValue::String("a".repeat(2048)),
        )]));
        let err = ExprEvaluator::eval_string("repeat(Big, 1000)", &env)
            .expect_err("repeat > 1 MiB must fail");
        assert!(matches!(err, CoreError::ExprError(_)));
    }

    #[test]
    fn compiled_expr_env_and_regex_cache_match_to_expr_value() {
        let msg = EnvMessage {
            mentioned: true,
            silent: false,
            from_scheduled: false,
            pinned: false,
            id: 42,
            from_id: 99,
            date: 1_704_110_400,
            message: "report v2 ready".into(),
            media: EnvMessageMedia {
                name: "report_2026.mp4".into(),
                size: 8_388_608,
                dc: 2,
            },
            views: 100,
            forwards: 5,
        };

        let prog = ExprEvaluator::compile(
            r#"Media.Size > 1000 && Media.Name matches "^report_\\d+\\.mp4$" && Message not matches "spam""#,
        )
        .expect("compile literal regex expr");
        assert!(prog.eval_bool_env(&msg).expect("eval_bool_env"));
        assert_eq!(
            prog.eval_bool_env(&msg).expect("eval_bool_env second call"),
            prog.eval_bool(&msg.to_expr_value()).expect("eval_bool")
        );

        let dyn_pat = ExprEvaluator::compile(r#"Media.Name matches (".*_" + "2026\\.mp4")"#)
            .expect("compile dynamic regex expr");
        assert!(
            dyn_pat
                .eval_bool_env(&msg)
                .expect("dynamic regex cache hit")
        );

        let bad = ExprEvaluator::compile(r#"Media.Name matches "[unclosed""#)
            .expect("compile deferred invalid regex");
        assert!(matches!(
            bad.eval_bool_env(&msg),
            Err(CoreError::ExprError(_))
        ));

        let fwd = ForwardEnv {
            from: ForwardFrom {
                id: 7,
                username: "alice".into(),
                visible_name: "Alice".into(),
            },
            message: msg,
        };
        let route_prog = ExprEvaluator::compile(r#"{ Peer: From.Username, Thread: Message.ID }"#)
            .expect("compile route");
        let rt_env = route_prog
            .eval_route_target_env(&fwd)
            .expect("eval_route_target_env");
        let rt_val = route_prog
            .eval_route_target(&fwd.to_expr_value())
            .expect("eval_route_target");
        assert_eq!(rt_env, rt_val);
        assert_eq!(rt_env.peer, "alice");
        assert_eq!(rt_env.thread, Some(42));
    }
}
