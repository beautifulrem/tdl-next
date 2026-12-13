from __future__ import annotations

import base64
import http.client
import json
import secrets
import threading
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any, Self, SupportsIndex
from urllib.parse import urlsplit

if TYPE_CHECKING:
    from harness._mock_dc_state import _MockClusterState

_ACTION_MAP: dict[str, str] = {
    "rpc_error": "RpcError",
    "RpcError": "RpcError",
    "tcp_reset": "TcpReset",
    "TcpReset": "TcpReset",
    "stall": "Stall",
    "Stall": "Stall",
    "cdn_reupload_needed": "CdnReuploadNeeded",
    "CdnReuploadNeeded": "CdnReuploadNeeded",
    "pass": "Pass",
    "Pass": "Pass",
}

_PARTICIPANT_FILTER_INT_TO_NAME: dict[int, str] = {
    0xB4608969: "admins",
    0xA3B54985: "kicked",
    0x1427A5E1: "banned",
    0xB0D1865B: "bots",
    0xDE3F3C79: "recent",
    0x0656AC47: "search",
    0x0656AC4B: "search",
}

_MEDIA_RPCS = frozenset(
    {
        "upload.getFile",
        "upload.getCdnFile",
        "upload.saveFilePart",
        "upload.saveBigFilePart",
    }
)
_NON_CONTROL_RPC_EXCLUSIONS = frozenset({"help.getConfig"}) | _MEDIA_RPCS


class _HttpStatusError(RuntimeError):
    def __init__(self, status: int, message: str) -> None:
        super().__init__(message)
        self.status = status


def _decode_bytes(val: Any) -> bytes:
    if isinstance(val, (bytes, bytearray)):
        return bytes(val)
    if isinstance(val, list):
        return bytes(int(x) & 0xFF for x in val)
    if isinstance(val, dict):
        if "hex" in val and isinstance(val["hex"], str):
            return bytes.fromhex(val["hex"])
        if "base64" in val and isinstance(val["base64"], str):
            return base64.b64decode(val["base64"])
    if isinstance(val, str):
        if val.startswith("hex:"):
            return bytes.fromhex(val[4:])
        if val.startswith("b64:"):
            return base64.b64decode(val[4:])
        if len(val) == 512 and all(c in "0123456789abcdefABCDEF" for c in val):
            return bytes.fromhex(val)
        return base64.b64decode(val)
    raise TypeError(f"Cannot decode bytes from {type(val).__name__}")


def _encode_b64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def _normalize_action(action: str) -> str:
    if action in _ACTION_MAP:
        return _ACTION_MAP[action]
    raise ValueError(f"Unsupported fault action {action!r}")


def _parse_dc_ports(raw: Mapping[str, Any]) -> dict[tuple[int, bool], int]:
    out: dict[tuple[int, bool], int] = {}
    for key, port_val in raw.items():
        key_s = str(key)
        if key_s.endswith("_media"):
            dc_id = int(key_s[: -len("_media")])
            media_only = True
        else:
            dc_id = int(key_s)
            media_only = False
        out[(dc_id, media_only)] = int(port_val)
    return out


class _ControlHttpClient:
    """Thread-safe loopback HTTP/1.1 JSON client for `tdl-mock-dc`."""

    def __init__(self, control_url: str) -> None:
        parsed = urlsplit(control_url)
        if parsed.scheme != "http" or not parsed.hostname or parsed.port is None:
            raise ValueError(f"Invalid tdl-mock-dc control_url: {control_url!r}")
        self.control_url = control_url.rstrip("/")
        self._host = parsed.hostname
        self._port = parsed.port
        self._lock = threading.Lock()

    def request(
        self,
        method: str,
        path: str,
        payload: Mapping[str, Any] | None = None,
        *,
        timeout: float = 15.0,
    ) -> dict[str, Any]:
        body_bytes: bytes | None = None
        headers = {"Connection": "close"}
        if payload is not None:
            body_bytes = json.dumps(payload, separators=(",", ":")).encode("utf-8")
            headers["Content-Type"] = "application/json"
            headers["Content-Length"] = str(len(body_bytes))

        with self._lock:
            conn = http.client.HTTPConnection(self._host, self._port, timeout=timeout)
            try:
                conn.request(method, path, body=body_bytes, headers=headers)
                resp = conn.getresponse()
                raw = resp.read()
                if resp.status >= 400:
                    text = raw.decode("utf-8", errors="replace")
                    raise _HttpStatusError(
                        resp.status,
                        f"tdl-mock-dc {method} {path} failed ({resp.status}): {text}",
                    )
                if not raw:
                    return {}
                parsed = json.loads(raw.decode("utf-8"))
                return parsed if isinstance(parsed, dict) else {"data": parsed}
            finally:
                conn.close()

    def get(self, path: str, *, timeout: float = 15.0) -> dict[str, Any]:
        return self.request("GET", path, None, timeout=timeout)

    def post(
        self,
        path: str,
        payload: Mapping[str, Any] | None = None,
        *,
        timeout: float = 15.0,
    ) -> dict[str, Any]:
        return self.request(
            "POST", path, payload if payload is not None else {}, timeout=timeout
        )


class _TrackedList(list[Any]):
    """List that notifies a callback after in-place mutations."""

    def __init__(
        self,
        iterable: Iterable[Any] = (),
        *,
        on_change: Callable[[], None] | None = None,
        on_item: Callable[[Any], None] | None = None,
    ) -> None:
        items = list(iterable)
        if on_item is not None:
            for item in items:
                on_item(item)
        super().__init__(items)
        self._on_change = on_change
        self._on_item = on_item

    def detach(self) -> None:
        self._on_change = None
        self._on_item = None

    def _notify(self) -> None:
        if self._on_change is not None:
            self._on_change()

    def append(self, item: Any) -> None:
        if self._on_item is not None:
            self._on_item(item)
        super().append(item)
        self._notify()

    def extend(self, iterable: Iterable[Any]) -> None:
        items = list(iterable)
        if self._on_item is not None:
            for item in items:
                self._on_item(item)
        super().extend(items)
        self._notify()

    def insert(self, index: SupportsIndex, item: Any) -> None:
        if self._on_item is not None:
            self._on_item(item)
        super().insert(index, item)
        self._notify()

    def pop(self, index: SupportsIndex = -1) -> Any:
        val = super().pop(index)
        self._notify()
        return val

    def remove(self, value: Any) -> None:
        super().remove(value)
        self._notify()

    def clear(self) -> None:
        super().clear()
        self._notify()

    def __setitem__(self, index: Any, value: Any) -> None:
        if self._on_item is not None:
            if isinstance(index, slice):
                vals = list(value)
                for item in vals:
                    self._on_item(item)
                value = vals
            else:
                self._on_item(value)
        super().__setitem__(index, value)
        self._notify()

    def __delitem__(self, index: Any) -> None:
        super().__delitem__(index)
        self._notify()

    def __iadd__(self, values: Iterable[Any]) -> Self:
        items = list(values)
        if self._on_item is not None:
            for item in items:
                self._on_item(item)
        super().__iadd__(items)
        self._notify()
        return self


@dataclass
class MockUser:
    id: int = 1001
    access_hash: int = 111122223333
    first_name: str = "Mock"
    last_name: str = "User"
    username: str = "mockuser"
    phone: str = "8613858528382"
    is_self: bool = True
    is_bot: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": int(self.id),
            "access_hash": int(self.access_hash),
            "first_name": self.first_name,
            "last_name": self.last_name,
            "username": self.username,
            "phone": self.phone,
            "is_self": bool(self.is_self),
            "is_bot": bool(self.is_bot),
        }


@dataclass
class MockForumTopic:
    id: int
    title: str
    date: int = 1700000000
    top_message: int = 1
    closed: bool = False
    pinned: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": int(self.id),
            "title": self.title,
            "date": int(self.date),
            "top_message": int(self.top_message),
            "closed": bool(self.closed),
            "pinned": bool(self.pinned),
        }


@dataclass
class MockChannel:
    id: int
    access_hash: int
    title: str
    username: str = ""
    megagroup: bool = False
    broadcast: bool = True
    noforwards: bool = False
    forum: bool = False
    participants: list[MockUser] = field(default_factory=list)
    linked_chat_id: int | None = None
    admins: list[MockUser] | None = None
    kicked: list[MockUser] | None = None
    banned: list[MockUser] | None = None
    bots: list[MockUser] | None = None
    topics: list[MockForumTopic] = field(default_factory=list)
    _state: _MockClusterState | None = field(
        default=None, init=False, repr=False, compare=False
    )
    _sync_suspended: bool = field(default=False, init=False, repr=False, compare=False)

    def __post_init__(self) -> None:
        self._wrap_collections()

    def _wrap_collections(self) -> None:
        object.__setattr__(
            self,
            "participants",
            _TrackedList(self.participants, on_change=self._on_participants_change),
        )
        object.__setattr__(
            self,
            "topics",
            _TrackedList(self.topics, on_change=self._on_topics_change),
        )
        for bucket in ("admins", "kicked", "banned", "bots"):
            val = getattr(self, bucket)
            if val is not None:
                object.__setattr__(
                    self,
                    bucket,
                    _TrackedList(val, on_change=self._on_participants_change),
                )

    def _on_participants_change(self) -> None:
        if self._state is not None and not self._sync_suspended:
            self._state._sync_channel_participants(self)

    def _on_topics_change(self) -> None:
        if self._state is not None and not self._sync_suspended:
            self._state._sync_channel_topics(self)

    def __setattr__(self, name: str, value: Any) -> None:
        state = getattr(self, "_state", None)
        if name == "id" and state is not None and value != self.id:
            raise ValueError("register a new channel to change a bound channel ID")
        if name == "participants":
            value = _TrackedList(value or [], on_change=self._on_participants_change)
        elif name == "topics":
            value = _TrackedList(value or [], on_change=self._on_topics_change)
        elif name in ("admins", "kicked", "banned", "bots") and value is not None:
            value = _TrackedList(value, on_change=self._on_participants_change)

        object.__setattr__(self, name, value)

        if name in ("_state", "_sync_suspended"):
            return
        if state is None or getattr(self, "_sync_suspended", False):
            return
        if name in ("participants", "admins", "kicked", "banned", "bots"):
            state._sync_channel_participants(self)
        elif name == "topics":
            state._sync_channel_topics(self)
        else:
            state._sync_channel(self)

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": int(self.id),
            "access_hash": int(self.access_hash),
            "title": self.title,
            "username": self.username,
            "megagroup": bool(self.megagroup),
            "broadcast": bool(self.broadcast),
            "noforwards": bool(self.noforwards),
            "forum": bool(self.forum),
            "linked_chat_id": self.linked_chat_id,
        }


@dataclass
class MockFile:
    file_id: int
    dc_id: int = 2
    data: bytes = b""
    file_name: str = "file.bin"
    mime_type: str = "application/octet-stream"
    file_reference: bytes = b"ref_v1"
    refreshed_reference: bytes = b"ref_v2"
    ref_expired: bool = False
    cdn_enabled: bool = False
    cdn_key: bytes = field(default_factory=lambda: secrets.token_bytes(32))
    cdn_iv: bytes = field(default_factory=lambda: secrets.token_bytes(16))
    cdn_file_token: bytes = field(default_factory=lambda: secrets.token_bytes(16))
    cdn_corrupt_hash: bool = False
    media_kind: str = "document"
    _state: _MockClusterState | None = field(
        default=None, init=False, repr=False, compare=False
    )

    def __setattr__(self, name: str, value: Any) -> None:
        state = getattr(self, "_state", None)
        if name == "file_id" and state is not None and value != self.file_id:
            raise ValueError("register a new file to change a bound file_id")
        object.__setattr__(self, name, value)
        if name == "_state":
            return
        if state is not None:
            if name in ("file_name", "mime_type", "media_kind"):
                state._sync_messages_for_file(self)
            else:
                state._sync_file(self)

    def to_dict(self) -> dict[str, Any]:
        return {
            "file_id": int(self.file_id),
            "dc_id": int(self.dc_id),
            "data_b64": _encode_b64(self.data),
            "file_reference_b64": _encode_b64(self.file_reference),
            "refreshed_reference_b64": _encode_b64(self.refreshed_reference),
            "ref_expired": bool(self.ref_expired),
            "cdn_enabled": bool(self.cdn_enabled),
            "cdn_key_b64": _encode_b64(self.cdn_key),
            "cdn_iv_b64": _encode_b64(self.cdn_iv),
            "cdn_file_token_b64": _encode_b64(self.cdn_file_token),
            "cdn_corrupt_hash": bool(self.cdn_corrupt_hash),
        }


@dataclass
class MockMessage:
    id: int
    peer_channel_id: int | None = None
    peer_user_id: int | None = None
    date: int = 1700000000
    text: str = ""
    file: MockFile | None = None
    grouped_id: int | None = None
    reply_to_msg_id: int | None = None
    noforwards: bool = False
    reply_to_top_id: int | None = None
    forum_topic: bool = False
    _state: _MockClusterState | None = field(
        default=None, init=False, repr=False, compare=False
    )

    def __setattr__(self, name: str, value: Any) -> None:
        state = getattr(self, "_state", None)
        if state is None or name == "_state":
            object.__setattr__(self, name, value)
            return
        chat = self.peer_channel_id or self.peer_user_id
        if chat is None or not any(m is self for m in state.messages.get(chat, ())):
            object.__setattr__(self, name, value)
            return
        if name in ("peer_channel_id", "peer_user_id") and getattr(self, name) != value:
            raise ValueError("replace the message to change its bound peer")
        object.__setattr__(self, name, value)
        if name == "id":
            state._sync_messages_for_chat(chat)
        else:
            state._sync_message(self)

    def to_dict(self) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "id": int(self.id),
            "peer_channel_id": self.peer_channel_id,
            "peer_user_id": self.peer_user_id,
            "date": int(self.date),
            "text": self.text,
            "grouped_id": self.grouped_id,
            "reply_to_msg_id": self.reply_to_msg_id,
            "noforwards": bool(self.noforwards),
            "reply_to_top_id": self.reply_to_top_id,
            "forum_topic": bool(self.forum_topic),
        }
        if self.file is not None:
            payload["file_id"] = int(self.file.file_id)
            payload["file_name"] = self.file.file_name
            payload["dc_id"] = int(self.file.dc_id)
            payload["mime_type"] = self.file.mime_type
            payload["media_kind"] = self.file.media_kind
        return payload


@dataclass(frozen=True, slots=True)
class _AuditEntry:
    """Mirrors `tdl_testkit::mock_dc::state::AuditEntry` JSON fields."""

    dc_id: int
    port: int = 0
    is_media_only: bool = False
    auth_key_id: int = 0
    session_id: int = 0
    rpc_name: str = ""
    takeout_id: int | None = None
    layer: int = 0
    without_updates: bool = False

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> _AuditEntry:
        return cls(
            dc_id=int(data.get("dc_id", 0)),
            port=int(data.get("port", 0)),
            is_media_only=bool(data.get("is_media_only", False)),
            auth_key_id=int(data.get("auth_key_id", 0)),
            session_id=int(data.get("session_id", 0)),
            rpc_name=str(data.get("rpc_name", "")),
            takeout_id=(
                int(data["takeout_id"]) if data.get("takeout_id") is not None else None
            ),
            layer=int(data.get("layer", 0)),
            without_updates=bool(data.get("without_updates", False)),
        )


@dataclass
class FaultRule:
    rpc_name: str
    action: str = "rpc_error"
    error_code: int = 400
    error_message: str = ""
    dc_id: int | None = None
    remaining: int | None = 1
    stall_seconds: float = 0.0
    participant_filter: str | int | None = None
    file_id: int | None = None

    def to_payload(self) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "rpc_name": self.rpc_name,
            "action": _normalize_action(self.action),
            "code": int(self.error_code),
            "message": self.error_message,
            "remaining": self.remaining,
            "stall_ms": max(0, round(self.stall_seconds * 1000)),
        }
        if self.dc_id is not None:
            payload["dc_id"] = int(self.dc_id)
        if self.participant_filter is not None:
            if isinstance(self.participant_filter, int):
                payload["participant_filter"] = _PARTICIPANT_FILTER_INT_TO_NAME.get(
                    self.participant_filter, str(self.participant_filter)
                )
            else:
                payload["participant_filter"] = str(self.participant_filter)
        if self.file_id is not None:
            payload["file_id"] = int(self.file_id)
        return payload


class FaultInjector:
    """HTTP-backed fault injection controller for `tdl-mock-dc`."""

    def __init__(self, http: _ControlHttpClient) -> None:
        self._http = http

    def add_rule(self, rule: FaultRule) -> None:
        self._http.post("/v1/faults/add", rule.to_payload())

    def clear(self) -> None:
        self._http.post("/v1/faults/clear", {})

    @property
    def triggered_history(self) -> list[str]:
        state = self._http.get("/v1/state")
        raw = state.get("triggered_history", [])
        return [str(x) for x in raw]

    def inject_flood_wait(
        self, rpc_name: str, seconds: int = 1, times: int = 1
    ) -> None:
        self.add_rule(
            FaultRule(
                rpc_name=rpc_name,
                action="rpc_error",
                error_code=420,
                error_message=f"FLOOD_WAIT_{seconds}",
                remaining=times,
            )
        )

    def inject_flood_premium_wait(
        self, rpc_name: str, seconds: int = 1, times: int = 1
    ) -> None:
        self.add_rule(
            FaultRule(
                rpc_name=rpc_name,
                action="rpc_error",
                error_code=420,
                error_message=f"FLOOD_PREMIUM_WAIT_{seconds}",
                remaining=times,
            )
        )

    def inject_takeout_init_delay(self, seconds: int = 1, times: int = 1) -> None:
        self.add_rule(
            FaultRule(
                rpc_name="account.initTakeoutSession",
                action="rpc_error",
                error_code=420,
                error_message=f"TAKEOUT_INIT_DELAY_{seconds}",
                remaining=times,
            )
        )

    def inject_file_reference_expired(self, times: int = 1) -> None:
        self.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=400,
                error_message="FILE_REFERENCE_EXPIRED",
                remaining=times,
            )
        )

    def inject_file_migrate(
        self, target_dc: int, times: int = 1, file_id: int | None = None
    ) -> None:
        self.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=303,
                error_message=f"FILE_MIGRATE_{target_dc}",
                remaining=times,
                file_id=file_id,
            )
        )

    def inject_cdn_reupload_needed(self, times: int = 1) -> None:
        self.add_rule(
            FaultRule(
                rpc_name="upload.getCdnFile",
                action="cdn_reupload_needed",
                remaining=times,
            )
        )

    def inject_chat_admin_required(
        self,
        times: int = 1,
        *,
        filters: Sequence[int | str] | None = ("admins", "kicked", "banned"),
    ) -> None:
        if filters is None:
            filter_str: str | None = None
        else:
            names = [
                _PARTICIPANT_FILTER_INT_TO_NAME.get(f, str(f))
                if isinstance(f, int)
                else str(f)
                for f in filters
            ]
            filter_str = ",".join(names) if names else None
        self.add_rule(
            FaultRule(
                rpc_name="channels.getParticipants",
                action="rpc_error",
                error_code=403,
                error_message="CHAT_ADMIN_REQUIRED",
                remaining=times,
                participant_filter=filter_str,
            )
        )

    def inject_tcp_reset(
        self, rpc_name: str, *, dc_id: int | None = None, times: int = 1
    ) -> None:
        self.add_rule(
            FaultRule(
                rpc_name=rpc_name,
                action="tcp_reset",
                dc_id=dc_id,
                remaining=times,
            )
        )

    def inject_stall(
        self,
        rpc_name: str,
        *,
        stall_seconds: float = 2.0,
        dc_id: int | None = None,
        times: int = 1,
    ) -> None:
        self.add_rule(
            FaultRule(
                rpc_name=rpc_name,
                action="stall",
                dc_id=dc_id,
                stall_seconds=stall_seconds,
                remaining=times,
            )
        )

    def set_partial_cdn_hashes_max_blocks(self, max_blocks: int) -> None:
        self._http.post(
            "/v1/faults/add",
            {"partial_cdn_hashes_max_blocks": int(max_blocks)},
        )
