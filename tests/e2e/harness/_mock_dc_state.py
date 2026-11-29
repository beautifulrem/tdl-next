from __future__ import annotations

import hashlib
import struct
from collections.abc import Iterable, Mapping, Sequence
from typing import Any

from harness._mock_dc_models import (
    _MEDIA_RPCS,
    _NON_CONTROL_RPC_EXCLUSIONS,
    FaultInjector,
    MockChannel,
    MockFile,
    MockMessage,
    MockUser,
    _AuditEntry,
    _ControlHttpClient,
    _decode_bytes,
    _encode_b64,
    _HttpStatusError,
    _TrackedList,
)


class _AuditLogProxy(list[_AuditEntry]):
    def __init__(self, state: _MockClusterState, items: Iterable[_AuditEntry]) -> None:
        super().__init__(items)
        self._state = state

    def clear(self) -> None:
        self._state._http.post("/v1/audit/clear", {})
        super().clear()


class _SentMediaProxy(list[dict[str, Any]]):
    def __init__(self, state: _MockClusterState, items: Iterable[dict[str, Any]]) -> None:
        super().__init__(items)
        self._state = state

    def clear(self) -> None:
        self._state._http.post("/v1/sent/clear", {})
        super().clear()


class _ForwardedMessagesProxy(list[dict[str, Any]]):
    def __init__(self, state: _MockClusterState, items: Iterable[dict[str, Any]]) -> None:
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
        state: _MockClusterState,
        items: Mapping[int, dict[int, bytes]],
    ) -> None:
        super().__init__(items)
        self._state = state

    def clear(self) -> None:
        self._state._http.post("/v1/uploaded/clear", {})
        super().clear()


class _AuthorizedKeysProxy(set[int]):
    def __init__(self, state: _MockClusterState, items: Iterable[int]) -> None:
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
    def __init__(self, state: _MockClusterState, items: Mapping[int, bytes]) -> None:
        super().__init__(items)
        self._state = state

    def __setitem__(self, key_id: int, auth_key: bytes) -> None:
        kid = int(key_id)
        raw = bytes(auth_key)
        super().__setitem__(kid, raw)
        self._state._local_auth_keys[kid] = raw
        self._state._seed_auth_key_remote(raw, auth_key_id=kid, authorized=True)


class _ChannelDictProxy(dict[int, MockChannel]):
    def __init__(self, state: _MockClusterState) -> None:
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
    def __init__(self, state: _MockClusterState) -> None:
        super().__init__()
        self._state = state

    def _wrap_messages(self, chat_id: int, msgs: Iterable[MockMessage]) -> _TrackedList:
        def _attach(m: MockMessage) -> None:
            m._state = self._state
            if m.peer_channel_id is None and m.peer_user_id is None:
                m._state = None
                m.peer_channel_id = chat_id
                m._state = self._state

        return _TrackedList(
            msgs,
            on_change=lambda: self._state._sync_messages_for_chat(chat_id),
            on_item=_attach,
        )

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


class _MockClusterState:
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
        entries = [_AuditEntry.from_dict(item) for item in data.get("audit_log", [])]
        return _AuditLogProxy(self, entries)

    def rpc_session_ids(self, dc_id: int | None = None) -> set[int]:
        data = self._fetch_state()
        entries = [_AuditEntry.from_dict(item) for item in data.get("audit_log", [])]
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
        entries = [_AuditEntry.from_dict(item) for item in data.get("audit_log", [])]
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
