from __future__ import annotations

import atexit
import base64
import contextlib
import hashlib
import http.client
import json
import os
import secrets
import select
import signal
import struct
import subprocess
import threading
import time
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Self
from urllib.parse import urlsplit

_REPO_ROOT = Path(__file__).resolve().parents[3]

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


def resolve_mock_dc_bin(binary_path: Path | str | None = None) -> Path:
    """Resolve the `tdl-mock-dc` executable path from explicit arg, env, or target dir."""
    if binary_path is not None:
        p = Path(binary_path).expanduser().resolve()
        if not (p.is_file() and os.access(p, os.X_OK)):
            raise FileNotFoundError(
                f"tdl-mock-dc binary {p} does not exist or is not executable"
            )
        return p

    explicit = os.environ.get("TDLN_MOCK_DC_BIN") or os.environ.get("TDL_MOCK_DC_BIN")
    if explicit:
        p = Path(explicit).expanduser().resolve()
        if not (p.is_file() and os.access(p, os.X_OK)):
            raise FileNotFoundError(
                f"TDL_MOCK_DC_BIN={explicit!r} does not exist or is not executable"
            )
        return p

    exe_name = "tdl-mock-dc.exe" if os.name == "nt" else "tdl-mock-dc"
    candidates = [
        _REPO_ROOT / "target" / "debug" / exe_name,
        _REPO_ROOT / "target" / "release" / exe_name,
    ]
    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand

    raise FileNotFoundError(
        "TDL_MOCK_DC_BIN is not set and no binary was found at "
        f"{candidates[0]} or {candidates[1]}. "
        "Build it with `cargo build --bin tdl-mock-dc` or set TDL_MOCK_DC_BIN."
    )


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
        return self.request("POST", path, payload if payload is not None else {}, timeout=timeout)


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

    def insert(self, index: int, item: Any) -> None:
        if self._on_item is not None:
            self._on_item(item)
        super().insert(index, item)
        self._notify()

    def pop(self, index: int = -1) -> Any:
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
    icon_color: int = 0x6FB9F0
    top_message: int = 1
    closed: bool = False
    pinned: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": int(self.id),
            "title": self.title,
            "date": int(self.date),
            "icon_color": int(self.icon_color),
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
    _state: MockClusterState | None = field(default=None, init=False, repr=False, compare=False)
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
        if name == "participants":
            value = _TrackedList(value or [], on_change=self._on_participants_change)
        elif name == "topics":
            value = _TrackedList(value or [], on_change=self._on_topics_change)
        elif name in ("admins", "kicked", "banned", "bots") and value is not None:
            value = _TrackedList(value, on_change=self._on_participants_change)

        object.__setattr__(self, name, value)

        if name in ("_state", "_sync_suspended"):
            return
        state = getattr(self, "_state", None)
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
    cdn_dc_id: int = 203
    cdn_key: bytes = field(default_factory=lambda: secrets.token_bytes(32))
    cdn_iv: bytes = field(default_factory=lambda: secrets.token_bytes(16))
    cdn_file_token: bytes = field(default_factory=lambda: secrets.token_bytes(16))
    cdn_corrupt_hash: bool = False
    media_kind: str = "document"
    width: int = 0
    height: int = 0
    duration: float = 0.0
    supports_streaming: bool = True
    _state: MockClusterState | None = field(default=None, init=False, repr=False, compare=False)

    def __setattr__(self, name: str, value: Any) -> None:
        object.__setattr__(self, name, value)
        if name == "_state":
            return
        state = getattr(self, "_state", None)
        if state is not None:
            state._sync_file(self)

    def to_dict(self) -> dict[str, Any]:
        return {
            "file_id": int(self.file_id),
            "dc_id": int(self.dc_id),
            "data_b64": _encode_b64(self.data),
            "file_name": self.file_name,
            "mime_type": self.mime_type,
            "file_reference_b64": _encode_b64(self.file_reference),
            "refreshed_reference_b64": _encode_b64(self.refreshed_reference),
            "ref_expired": bool(self.ref_expired),
            "cdn_enabled": bool(self.cdn_enabled),
            "cdn_dc_id": int(self.cdn_dc_id),
            "cdn_key_b64": _encode_b64(self.cdn_key),
            "cdn_iv_b64": _encode_b64(self.cdn_iv),
            "cdn_file_token_b64": _encode_b64(self.cdn_file_token),
            "cdn_corrupt_hash": bool(self.cdn_corrupt_hash),
            "media_kind": self.media_kind,
            "width": int(self.width),
            "height": int(self.height),
            "duration": float(self.duration),
            "supports_streaming": bool(self.supports_streaming),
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
    _state: MockClusterState | None = field(default=None, init=False, repr=False, compare=False)

    def __setattr__(self, name: str, value: Any) -> None:
        object.__setattr__(self, name, value)
        if name == "_state":
            return
        state = getattr(self, "_state", None)
        if state is not None:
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


@dataclass(frozen=True)
class AuditEntry:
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
    def from_dict(cls, data: Mapping[str, Any]) -> AuditEntry:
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

    def inject_flood_wait(self, rpc_name: str, seconds: int = 1, times: int = 1) -> None:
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


class _AuditLogProxy(list[AuditEntry]):
    def __init__(self, state: MockClusterState, items: Iterable[AuditEntry]) -> None:
        super().__init__(items)
        self._state = state

    def clear(self) -> None:
        self._state._http.post("/v1/audit/clear", {})
        super().clear()


class _SentMediaProxy(list[dict[str, Any]]):
    def __init__(self, state: MockClusterState, items: Iterable[dict[str, Any]]) -> None:
        super().__init__(items)
        self._state = state

    def clear(self) -> None:
        self._state._http.post("/v1/sent/clear", {})
        super().clear()


class _ForwardedMessagesProxy(list[dict[str, Any]]):
    def __init__(self, state: MockClusterState, items: Iterable[dict[str, Any]]) -> None:
        super().__init__(items)
        self._state = state

    def clear(self) -> None:
        try:
            self._state._http.post("/v1/forwarded/clear", {})
        except _HttpStatusError as exc:
            if exc.status in (404, 405):
                self._state._http.post("/v1/sent/clear", {})
            else:
                raise
        super().clear()


class _UploadedPartsProxy(dict[int, dict[int, bytes]]):
    def __init__(
        self,
        state: MockClusterState,
        items: Mapping[int, dict[int, bytes]],
    ) -> None:
        super().__init__(items)
        self._state = state

    def clear(self) -> None:
        self._state._http.post("/v1/uploaded/clear", {})
        super().clear()


class _AuthorizedKeysProxy(set[int]):
    def __init__(self, state: MockClusterState, items: Iterable[int]) -> None:
        super().__init__(items)
        self._state = state

    def add(self, element: int) -> None:
        key_id = int(element)
        super().add(key_id)
        key_bytes = self._state._local_auth_keys.get(key_id)
        if key_bytes is not None:
            self._state._seed_auth_key_remote(
                key_bytes, auth_key_id=key_id, authorized=True
            )


class _AuthKeysProxy(dict[int, bytes]):
    def __init__(self, state: MockClusterState, items: Mapping[int, bytes]) -> None:
        super().__init__(items)
        self._state = state

    def __setitem__(self, key_id: int, auth_key: bytes) -> None:
        kid = int(key_id)
        raw = bytes(auth_key)
        super().__setitem__(kid, raw)
        self._state._local_auth_keys[kid] = raw
        self._state._seed_auth_key_remote(raw, auth_key_id=kid, authorized=True)


class _ChannelDictProxy(dict[int, MockChannel]):
    def __init__(self, state: MockClusterState) -> None:
        super().__init__()
        self._state = state

    def set_local(self, cid: int, ch: MockChannel) -> None:
        ch._state = self._state
        super().__setitem__(int(cid), ch)

    def __setitem__(self, key: int, value: MockChannel) -> None:
        cid = int(key)
        value._state = self._state
        super().__setitem__(cid, value)
        self._state._sync_channel(value)
        if (
            value.participants
            or value.admins is not None
            or value.kicked is not None
            or value.banned is not None
            or value.bots is not None
        ):
            self._state._sync_channel_participants(value)
        if value.topics:
            self._state._sync_channel_topics(value)


class _MessageDictProxy(dict[int, _TrackedList]):
    def __init__(self, state: MockClusterState) -> None:
        super().__init__()
        self._state = state

    def _wrap_messages(self, chat_id: int, msgs: Iterable[MockMessage]) -> _TrackedList:
        def _attach(m: MockMessage) -> None:
            m._state = self._state
            if m.peer_channel_id is None and m.peer_user_id is None:
                m._state = None
                m.peer_channel_id = chat_id
                m._state = self._state

        wrapped = _TrackedList(
            msgs,
            on_change=lambda: self._state._sync_messages_for_chat(chat_id),
            on_item=_attach,
        )
        return wrapped

    def set_local(self, chat_id: int, msgs: Iterable[MockMessage]) -> None:
        cid = int(chat_id)
        for m in msgs:
            m._state = self._state
        super().__setitem__(
            cid,
            _TrackedList(
                msgs,
                on_change=lambda c=cid: self._state._sync_messages_for_chat(c),
                on_item=lambda m, c=cid: self._attach_single(c, m),
            ),
        )

    def _attach_single(self, chat_id: int, msg: MockMessage) -> None:
        msg._state = self._state
        if msg.peer_channel_id is None and msg.peer_user_id is None:
            object.__setattr__(msg, "peer_channel_id", chat_id)

    def __setitem__(self, key: int, value: Sequence[MockMessage]) -> None:
        cid = int(key)
        wrapped = self._wrap_messages(cid, value)
        super().__setitem__(cid, wrapped)
        self._state._sync_messages_for_chat(cid)

    def setdefault(
        self, key: int, default: Iterable[MockMessage] | None = None
    ) -> _TrackedList:
        cid = int(key)
        if cid in self:
            return self[cid]
        wrapped = self._wrap_messages(cid, default or ())
        super().__setitem__(cid, wrapped)
        if wrapped:
            self._state._sync_messages_for_chat(cid)
        return wrapped


def _normalize_sent_record(rec: Mapping[str, Any]) -> dict[str, Any]:
    out = dict(rec)
    if "peer_id" not in out and "to_peer_id" in out:
        out["peer_id"] = out["to_peer_id"]
    if "caption" not in out:
        if "message" in out and out["message"] is not None:
            out["caption"] = out["message"]
        else:
            out["caption"] = ""
    if "captions" not in out and "album_captions" in out:
        out["captions"] = list(out["album_captions"] or [])
    if "silent" not in out:
        out["silent"] = False
    if "entities" not in out:
        out["entities"] = []
    if "media_kind" not in out:
        out["media_kind"] = "text" if out.get("rpc") == "messages.sendMessage" else "document"
    return out


class MockClusterState:
    """HTTP-synchronized cluster state view for `MultiDcMockCluster`."""

    def __init__(
        self,
        http: _ControlHttpClient,
        dc_ports: dict[tuple[int, bool], int],
    ) -> None:
        self._http = http
        self.faults = FaultInjector(http)
        self.dc_ports: dict[tuple[int, bool], int] = dict(dc_ports)

        self._self_user = MockUser()
        self._expected_phone_code = "12345"
        self._require_2fa = False
        self._expected_password: str | None = None
        self._qr_polls_before_success = 1
        self._qr_migrate_dc: int | None = None

        self._local_auth_keys: dict[int, bytes] = {}
        self.files: dict[int, MockFile] = {}
        self.channels = _ChannelDictProxy(self)
        self.messages = _MessageDictProxy(self)

    def _reset_local_and_seed_defaults(self) -> None:
        self._self_user = MockUser()
        self._expected_phone_code = "12345"
        self._require_2fa = False
        self._expected_password = None
        self._qr_polls_before_success = 1
        self._qr_migrate_dc = None
        self._local_auth_keys.clear()
        self.files.clear()
        dict.clear(self.channels)
        dict.clear(self.messages)
        self._populate_local_defaults()

    def _populate_local_defaults(self) -> None:
        """Mirror default user 1001, channel 2001, and msg 10 already seeded by `tdl-mock-dc`."""
        default_user = MockUser()
        self._self_user = default_user
        default_ch = MockChannel(
            id=2001,
            access_hash=222233334444,
            title="Test Channel 测试频道",
            username="testchannel",
            participants=[default_user],
        )
        default_msg = MockMessage(
            id=10,
            peer_channel_id=2001,
            peer_user_id=None,
            date=1700000000,
            text="Hello from mock channel",
        )
        self.channels.set_local(2001, default_ch)
        self.messages.set_local(2001, [default_msg])

    def _fetch_state(self) -> dict[str, Any]:
        return self._http.get("/v1/state")

    # -- Sync helpers --

    def _sync_channel(self, ch: MockChannel) -> None:
        self._http.post("/v1/seed/channel", ch.to_dict())

    def _sync_channel_participants(self, ch: MockChannel) -> None:
        seen_users: dict[int, MockUser] = {}
        for bucket in (ch.participants, ch.admins, ch.kicked, ch.banned, ch.bots):
            if bucket:
                for user in bucket:
                    seen_users[user.id] = user
        for user in seen_users.values():
            self._http.post("/v1/seed/user", user.to_dict())
        payload: dict[str, Any] = {
            "channel_id": int(ch.id),
            "participants": [u.to_dict() for u in ch.participants],
        }
        if ch.admins is not None:
            payload["admins"] = [u.to_dict() for u in ch.admins]
        if ch.kicked is not None:
            payload["kicked"] = [u.to_dict() for u in ch.kicked]
        if ch.banned is not None:
            payload["banned"] = [u.to_dict() for u in ch.banned]
        if ch.bots is not None:
            payload["bots"] = [u.to_dict() for u in ch.bots]
        self._http.post("/v1/seed/participants", payload)

    def _sync_channel_topics(self, ch: MockChannel) -> None:
        self._http.post(
            "/v1/seed/forum_topics",
            {
                "channel_id": int(ch.id),
                "topics": [t.to_dict() for t in ch.topics],
            },
        )

    def _sync_file(self, f: MockFile) -> None:
        self._http.post("/v1/seed/file", f.to_dict())

    def _sync_message(self, msg: MockMessage) -> None:
        if msg.file is not None and msg.file.file_id not in self.files:
            msg.file._state = self
            self.files[msg.file.file_id] = msg.file
            self._sync_file(msg.file)
        self._http.post("/v1/seed/message", msg.to_dict())

    def _sync_messages_for_chat(self, chat_id: int) -> None:
        for msg in self.messages.get(chat_id, ()):
            self._sync_message(msg)

    def _seed_auth_key_remote(
        self,
        auth_key: bytes,
        *,
        auth_key_id: int | None = None,
        dc_id: int | None = None,
        authorized: bool = True,
    ) -> int:
        if auth_key_id is None:
            auth_key_id = struct.unpack("<q", hashlib.sha1(auth_key).digest()[12:20])[0]
        payload: dict[str, Any] = {
            "auth_key_id": int(auth_key_id),
            "auth_key_b64": _encode_b64(auth_key),
            "authorized": bool(authorized),
        }
        if dc_id is not None:
            payload["dc_id"] = int(dc_id)
        self._http.post("/v1/seed/auth_key", payload)
        return auth_key_id

    # -- Properties synced with auth_config / seed --

    @property
    def self_user(self) -> MockUser:
        return self._self_user

    @self_user.setter
    def self_user(self, user: MockUser) -> None:
        self._self_user = user
        self._http.post("/v1/seed/user", user.to_dict())
        self._http.post("/v1/auth_config", {"self_user": user.to_dict()})

    @property
    def expected_phone_code(self) -> str:
        return self._expected_phone_code

    @expected_phone_code.setter
    def expected_phone_code(self, code: str) -> None:
        self._expected_phone_code = str(code)
        self._http.post("/v1/auth_config", {"expected_phone_code": self._expected_phone_code})

    @property
    def require_2fa(self) -> bool:
        return self._require_2fa

    @require_2fa.setter
    def require_2fa(self, enabled: bool) -> None:
        self._require_2fa = bool(enabled)
        self._http.post("/v1/auth_config", {"require_2fa": self._require_2fa})

    @property
    def expected_password(self) -> str | None:
        return self._expected_password

    @expected_password.setter
    def expected_password(self, password: str | None) -> None:
        self._expected_password = password
        self._http.post("/v1/auth_config", {"expected_password": password})

    @property
    def qr_polls_before_success(self) -> int:
        return self._qr_polls_before_success

    @qr_polls_before_success.setter
    def qr_polls_before_success(self, count: int) -> None:
        self._qr_polls_before_success = int(count)
        self._http.post(
            "/v1/auth_config",
            {"qr_polls_before_success": self._qr_polls_before_success},
        )

    @property
    def qr_migrate_dc(self) -> int | None:
        return self._qr_migrate_dc

    @qr_migrate_dc.setter
    def qr_migrate_dc(self, dc_id: int | None) -> None:
        self._qr_migrate_dc = int(dc_id) if dc_id is not None else None
        self._http.post("/v1/auth_config", {"qr_migrate_dc": self._qr_migrate_dc})

    # -- Registration & live inspection properties --

    def register_file(
        self, f: MockFile, *, chat_id: int = 2001, msg_id: int = 11
    ) -> MockMessage:
        f._state = self
        self.files[f.file_id] = f
        self._sync_file(f)

        msg = MockMessage(
            id=msg_id,
            peer_channel_id=chat_id,
            peer_user_id=None,
            date=1700000100,
            text=f"File {f.file_name}",
            file=f,
        )
        msg._state = self
        bucket = dict.get(self.messages, chat_id)
        if bucket is None:
            self.messages.set_local(chat_id, [msg])
        else:
            list.append(bucket, msg)
        self._sync_message(msg)
        return msg

    @property
    def audit_log(self) -> _AuditLogProxy:
        data = self._fetch_state()
        entries = [AuditEntry.from_dict(item) for item in data.get("audit_log", [])]
        return _AuditLogProxy(self, entries)

    def rpc_session_ids(self, dc_id: int | None = None) -> set[int]:
        data = self._fetch_state()
        entries = [AuditEntry.from_dict(item) for item in data.get("audit_log", [])]
        ids = {
            e.session_id
            for e in entries
            if not e.is_media_only
            and e.rpc_name not in _NON_CONTROL_RPC_EXCLUSIONS
            and (dc_id is None or e.dc_id == dc_id)
        }
        if not ids and dc_id is None:
            return {int(x) for x in data.get("rpc_session_ids", [])}
        return ids

    def media_session_ids(self, dc_id: int | None = None) -> set[int]:
        data = self._fetch_state()
        entries = [AuditEntry.from_dict(item) for item in data.get("audit_log", [])]
        ids = {
            e.session_id
            for e in entries
            if e.rpc_name in _MEDIA_RPCS and (dc_id is None or e.dc_id == dc_id)
        }
        if not ids and dc_id is None:
            return {int(x) for x in data.get("media_session_ids", [])}
        return ids

    def has_isolated_media_sessions(self) -> bool:
        media = self.media_session_ids()
        rpc = self.rpc_session_ids()
        return bool(media) and bool(rpc) and media.isdisjoint(rpc)

    @property
    def sent_media(self) -> _SentMediaProxy:
        data = self._fetch_state()
        raw = data.get("sent_records", data.get("sent_media", []))
        return _SentMediaProxy(self, [_normalize_sent_record(r) for r in raw])

    @property
    def forwarded_messages(self) -> _ForwardedMessagesProxy:
        data = self._fetch_state()
        raw = data.get("forwarded_messages", [])
        return _ForwardedMessagesProxy(self, [dict(r) for r in raw])

    @property
    def uploaded_parts(self) -> _UploadedPartsProxy:
        data = self._fetch_state()
        raw_parts = data.get("uploaded_parts", {})
        parsed: dict[int, dict[int, bytes]] = {}
        if isinstance(raw_parts, Mapping):
            for fid_key, parts_map in raw_parts.items():
                fid = int(fid_key)
                inner: dict[int, bytes] = {}
                if isinstance(parts_map, Mapping):
                    for part_key, part_val in parts_map.items():
                        inner[int(part_key)] = _decode_bytes(part_val)
                parsed[fid] = inner
        return _UploadedPartsProxy(self, parsed)

    @property
    def authorized_keys(self) -> _AuthorizedKeysProxy:
        data = self._fetch_state()
        raw = data.get("authorized_key_ids", data.get("authorized_keys", []))
        return _AuthorizedKeysProxy(self, (int(x) for x in raw))

    @property
    def auth_keys(self) -> _AuthKeysProxy:
        data = self._fetch_state()
        raw = data.get("auth_keys", {})
        parsed: dict[int, bytes] = dict(self._local_auth_keys)
        if isinstance(raw, Mapping):
            for key_id_s, val in raw.items():
                parsed[int(key_id_s)] = _decode_bytes(val)
        return _AuthKeysProxy(self, parsed)

    @property
    def active_takeouts(self) -> set[int]:
        data = self._fetch_state()
        return {int(x) for x in data.get("active_takeouts", [])}


@dataclass
class _PooledMockDaemon:
    bin_path: Path
    host: str
    proc: subprocess.Popen[bytes]
    control_url: str
    dc1_endpoint: str
    public_key_pem: str
    cdn_public_key_pem: str
    dc_ports: dict[tuple[int, bool], int]
    http: _ControlHttpClient


def _terminate_proc(proc: subprocess.Popen[bytes]) -> None:
    if proc.poll() is None:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        except PermissionError:
            proc.terminate()
        try:
            proc.wait(timeout=3.0)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            except PermissionError:
                proc.kill()
            with contextlib.suppress(subprocess.TimeoutExpired):
                proc.wait(timeout=3.0)
    for stream in (proc.stdin, proc.stdout, proc.stderr):
        if stream is not None:
            with contextlib.suppress(OSError):
                stream.close()


_POOL_LOCK = threading.Lock()
_IDLE_DAEMONS: list[_PooledMockDaemon] = []


class MultiDcMockCluster:
    """Subprocess & HTTP control-plane wrapper around the `tdl-mock-dc` Rust server."""

    def __init__(
        self,
        host: str = "127.0.0.1",
        binary_path: Path | str | None = None,
        *,
        reuse: bool | None = None,
    ) -> None:
        self._host = host
        self._binary_path = binary_path
        self._reuse = (binary_path is None and host == "127.0.0.1") if reuse is None else bool(reuse)
        self._leased_daemon: _PooledMockDaemon | None = None
        self._proc: subprocess.Popen[bytes] | None = None
        self._http: _ControlHttpClient | None = None
        self._state: MockClusterState | None = None
        self._dc1_endpoint = ""
        self._public_key_pem = ""
        self._cdn_public_key_pem = ""
        self._control_url = ""

    @property
    def host(self) -> str:
        return self._host

    @property
    def control_url(self) -> str:
        if not self._control_url:
            raise RuntimeError("MultiDcMockCluster has not been started")
        return self._control_url

    @property
    def dc1_endpoint(self) -> str:
        if not self._dc1_endpoint:
            raise RuntimeError("MultiDcMockCluster has not been started")
        return self._dc1_endpoint

    @property
    def public_key_pem(self) -> str:
        if not self._public_key_pem:
            raise RuntimeError("MultiDcMockCluster has not been started")
        return self._public_key_pem

    @property
    def cdn_public_key_pem(self) -> str:
        if not self._cdn_public_key_pem:
            raise RuntimeError("MultiDcMockCluster has not been started")
        return self._cdn_public_key_pem

    @property
    def state(self) -> MockClusterState:
        if self._state is None:
            raise RuntimeError("MultiDcMockCluster has not been started")
        return self._state

    @property
    def faults(self) -> FaultInjector:
        return self.state.faults

    def dc_map_env(self) -> dict[str, str]:
        return {
            "TDLN_MTPROTO_ENDPOINT": self.dc1_endpoint,
            "TDLN_TEST_DC_PUBKEY": self.public_key_pem,
            "TDLN_TEST_CDN_PUBKEY": self.cdn_public_key_pem,
        }

    def _attach_daemon(self, daemon: _PooledMockDaemon, *, leased: bool) -> None:
        self._leased_daemon = daemon if leased else None
        self._proc = daemon.proc
        self._control_url = daemon.control_url
        self._dc1_endpoint = daemon.dc1_endpoint
        self._public_key_pem = daemon.public_key_pem
        self._cdn_public_key_pem = daemon.cdn_public_key_pem
        self._http = daemon.http
        self._state = MockClusterState(daemon.http, daemon.dc_ports)
        self._state._populate_local_defaults()

    def start(self, *, startup_timeout: float = 10.0) -> MultiDcMockCluster:
        if self._proc is not None:
            return self

        bin_path = resolve_mock_dc_bin(self._binary_path)
        if self._reuse:
            while True:
                candidate: _PooledMockDaemon | None = None
                with _POOL_LOCK:
                    for idx, item in enumerate(_IDLE_DAEMONS):
                        if item.bin_path == bin_path and item.host == self._host:
                            candidate = _IDLE_DAEMONS.pop(idx)
                            break
                if candidate is None:
                    break
                if candidate.proc.poll() is None:
                    try:
                        candidate.http.post("/v1/reset", {}, timeout=5.0)
                        self._attach_daemon(candidate, leased=True)
                        return self
                    except (OSError, RuntimeError):
                        pass
                _terminate_proc(candidate.proc)

        proc = subprocess.Popen(
            [str(bin_path), "--control-addr", f"{self._host}:0"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        self._proc = proc

        try:
            handshake = self._read_startup_handshake(proc, timeout=startup_timeout)
            control_url = str(handshake["control_url"]).rstrip("/")
            dc1_endpoint = str(handshake["dc1_endpoint"])
            public_key_pem = str(handshake["dc_pubkey_pem"])
            cdn_public_key_pem = str(handshake["cdn_pubkey_pem"])
            dc_ports = _parse_dc_ports(handshake.get("dc_ports", {}))

            http = _ControlHttpClient(control_url)
            health = http.get("/v1/health", timeout=5.0)
            if not health.get("ok"):
                raise RuntimeError(f"tdl-mock-dc /v1/health returned unexpected payload: {health!r}")

            daemon = _PooledMockDaemon(
                bin_path=bin_path,
                host=self._host,
                proc=proc,
                control_url=control_url,
                dc1_endpoint=dc1_endpoint,
                public_key_pem=public_key_pem,
                cdn_public_key_pem=cdn_public_key_pem,
                dc_ports=dc_ports,
                http=http,
            )
            self._attach_daemon(daemon, leased=self._reuse)
            return self
        except Exception:
            self.stop()
            raise

    @staticmethod
    def _read_startup_handshake(
        proc: subprocess.Popen[bytes], *, timeout: float
    ) -> dict[str, Any]:
        if proc.stdout is None:
            raise RuntimeError("tdl-mock-dc stdout pipe unavailable")

        stdout_fd = proc.stdout.fileno()
        buf = bytearray()
        deadline = time.monotonic() + timeout

        while time.monotonic() < deadline:
            remaining = max(0.01, deadline - time.monotonic())
            readable, _, _ = select.select([stdout_fd], [], [], min(0.2, remaining))
            if readable:
                chunk = os.read(stdout_fd, 4096)
                if chunk:
                    buf.extend(chunk)
                    if b"\n" in buf:
                        line, _ = buf.split(b"\n", 1)
                        text = line.decode("utf-8", errors="replace").strip()
                        if text:
                            return json.loads(text)
                elif proc.poll() is not None:
                    break
            elif proc.poll() is not None:
                # Drain any remaining stdout after early exit
                try:
                    rest = os.read(stdout_fd, 65536)
                    if rest:
                        buf.extend(rest)
                except OSError:
                    pass
                if b"\n" in buf:
                    line, _ = buf.split(b"\n", 1)
                    text = line.decode("utf-8", errors="replace").strip()
                    if text:
                        return json.loads(text)
                break

        stderr_text = ""
        if proc.stderr is not None:
            try:
                os.set_blocking(proc.stderr.fileno(), False)
                stderr_bytes = proc.stderr.read() or b""
                stderr_text = stderr_bytes.decode("utf-8", errors="replace")
            except OSError:
                pass
        stdout_text = buf.decode("utf-8", errors="replace")
        if proc.poll() is not None:
            raise RuntimeError(
                f"tdl-mock-dc exited prematurely ({proc.returncode}) before emitting handshake.\n"
                f"stdout: {stdout_text!r}\nstderr: {stderr_text!r}"
            )
        raise TimeoutError(
            f"Timed out waiting {timeout}s for tdl-mock-dc startup JSON.\n"
            f"stdout: {stdout_text!r}\nstderr: {stderr_text!r}"
        )

    def stop(self) -> None:
        leased = self._leased_daemon
        self._leased_daemon = None
        proc = self._proc
        self._proc = None
        self._http = None
        self._state = None
        if leased is not None and proc is not None and proc.poll() is None:
            with _POOL_LOCK:
                _IDLE_DAEMONS.append(leased)
            return
        if proc is not None:
            _terminate_proc(proc)

    def reset(self) -> None:
        if self._http is None or self._state is None:
            raise RuntimeError("MultiDcMockCluster has not been started")
        self._http.post("/v1/reset", {})
        self._state._reset_local_and_seed_defaults()

    def clear_audit(self) -> None:
        if self._http is None:
            raise RuntimeError("MultiDcMockCluster has not been started")
        self._http.post("/v1/audit/clear", {})

    def clear_sent(self) -> None:
        if self._http is None:
            raise RuntimeError("MultiDcMockCluster has not been started")
        self._http.post("/v1/sent/clear", {})

    def clear_uploaded(self) -> None:
        if self._http is None:
            raise RuntimeError("MultiDcMockCluster has not been started")
        self._http.post("/v1/uploaded/clear", {})

    def seed_auth_key(
        self,
        auth_key: bytes,
        *,
        auth_key_id: int | None = None,
        dc_id: int | None = None,
        authorized: bool = True,
    ) -> int:
        kid = self.state._seed_auth_key_remote(
            auth_key,
            auth_key_id=auth_key_id,
            dc_id=dc_id,
            authorized=authorized,
        )
        self.state._local_auth_keys[kid] = bytes(auth_key)
        return kid

    def __enter__(self) -> Self:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()


_SHARED_NET_LOCK = threading.Lock()
_SHARED_NET_CLUSTER: MultiDcMockCluster | None = None


def shutdown_mock_dc_pool() -> None:
    global _SHARED_NET_CLUSTER
    with _POOL_LOCK:
        daemons = list(_IDLE_DAEMONS)
        _IDLE_DAEMONS.clear()
    for d in daemons:
        _terminate_proc(d.proc)
    with _SHARED_NET_LOCK:
        cluster = _SHARED_NET_CLUSTER
        _SHARED_NET_CLUSTER = None
    if cluster is not None:
        cluster.stop()


atexit.register(shutdown_mock_dc_pool)


def _get_shared_net_http() -> _ControlHttpClient:
    global _SHARED_NET_CLUSTER
    with _SHARED_NET_LOCK:
        if (
            _SHARED_NET_CLUSTER is None
            or _SHARED_NET_CLUSTER._proc is None
            or _SHARED_NET_CLUSTER._proc.poll() is not None
            or _SHARED_NET_CLUSTER._http is None
        ):
            if _SHARED_NET_CLUSTER is not None:
                _SHARED_NET_CLUSTER.stop()
            cluster = MultiDcMockCluster(reuse=False)
            cluster.start()
            _SHARED_NET_CLUSTER = cluster
        assert _SHARED_NET_CLUSTER._http is not None
        return _SHARED_NET_CLUSTER._http


from harness.net_client import (
    NTP_EPOCH_OFFSET,
    MockHttpProxyServer,
    MockNtpServer,
    MockSocks5Server,
    MockUpdateServer,
    register_net_http_provider,
)

register_net_http_provider(_get_shared_net_http)


__all__ = [
    "NTP_EPOCH_OFFSET",
    "AuditEntry",
    "FaultInjector",
    "FaultRule",
    "MockChannel",
    "MockClusterState",
    "MockFile",
    "MockForumTopic",
    "MockHttpProxyServer",
    "MockMessage",
    "MockNtpServer",
    "MockSocks5Server",
    "MockUpdateServer",
    "MockUser",
    "MultiDcMockCluster",
    "resolve_mock_dc_bin",
    "shutdown_mock_dc_pool",
]
