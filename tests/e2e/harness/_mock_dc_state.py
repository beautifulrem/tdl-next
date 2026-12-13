from __future__ import annotations

import hashlib
import struct
from collections import UserDict
from collections.abc import Iterable, Mapping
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
    def __init__(
        self, state: _MockClusterState, items: Iterable[dict[str, Any]]
    ) -> None:
        super().__init__(items)
        self._state = state

    def clear(self) -> None:
        self._state._http.post("/v1/sent/clear", {"kind": "sent_media"})
        super().clear()


class _ForwardedMessagesProxy(list[dict[str, Any]]):
    def __init__(
        self, state: _MockClusterState, items: Iterable[dict[str, Any]]
    ) -> None:
        super().__init__(items)
        self._state = state

    def clear(self) -> None:
        self._state._http.post("/v1/forwarded/clear", {})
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


class _AuthKeysProxy(UserDict[int, bytes]):
    def __init__(self, state: _MockClusterState, items: Mapping[int, bytes]) -> None:
        self._state = state
        super().__init__()
        self.data.update(items)

    def __setitem__(self, key: int, item: bytes) -> None:
        kid = int(key)
        raw = bytes(item)
        self.data[kid] = raw
        self._state._local_auth_keys[kid] = raw
        self._state._seed_auth_key_remote(raw, auth_key_id=kid, authorized=True)


class _ChannelDictProxy(UserDict[int, MockChannel]):
    def __init__(self, state: _MockClusterState) -> None:
        self._state = state
        super().__init__()

    def set_local(self, cid: int, ch: MockChannel) -> None:
        if int(cid) != ch.id:
            raise ValueError("channel ID must match the channel index")
        old = self.data.get(int(cid))
        if old is not None and old is not ch:
            old._state = None
        ch._state = self._state
        self.data[int(cid)] = ch

    def reset_local(self) -> None:
        for ch in self.data.values():
            ch._state = None
        self.data.clear()

    def __setitem__(self, key: int, item: MockChannel) -> None:
        cid = int(key)
        self.set_local(cid, item)
        self._state._sync_channel(item)
        self._state._sync_channel_participants(item)
        self._state._sync_channel_topics(item)


class _MessageDictProxy(UserDict[int, _TrackedList]):
    def __init__(self, state: _MockClusterState) -> None:
        self._state = state
        self._peer_fields: dict[int, str] = {}
        super().__init__()

    def reset_local(self) -> None:
        for bucket in self.data.values():
            bucket.detach()
        self.data.clear()
        self._peer_fields.clear()

    def peer_field(self, chat_id: int) -> str:
        # An empty replacement has no message from which to infer its peer.
        return self._peer_fields.get(chat_id, "peer_id")

    def _attach_messages(self, chat_id: int, messages: list[MockMessage]) -> None:
        if not messages:
            return
        # Validate before binding any message, changing the empty-history
        # target, or registering a replacement for a file in another chat.
        private = messages[0].peer_user_id is not None
        for msg in messages:
            peer = (msg.peer_channel_id, msg.peer_user_id)
            valid = (
                peer == (None, chat_id)
                if private
                else peer in ((chat_id, None), (None, None))
            )
            if not valid:
                raise ValueError("message peer does not match the history")
        self._peer_fields[chat_id] = "peer_user_id" if private else "peer_channel_id"
        for msg in messages:
            if not private and msg.peer_channel_id is None:
                object.__setattr__(msg, "peer_channel_id", chat_id)
            msg._state = self._state

    def _wrap_messages(self, chat_id: int, msgs: Iterable[MockMessage]) -> _TrackedList:
        return _TrackedList(
            msgs,
            on_change=lambda c=chat_id: self._state._sync_messages_for_chat(c),
            on_items=lambda items, c=chat_id: self._attach_messages(c, items),
        )

    def set_local(self, chat_id: int, msgs: Iterable[MockMessage]) -> None:
        cid = int(chat_id)
        replacement = self._wrap_messages(cid, msgs)
        if (old := self.data.get(cid)) is not None:
            old.detach()
        self.data[cid] = replacement

    def add_channel_message(self, chat_id: int, msg: MockMessage) -> None:
        # Registration sends a single message. Never replay a same-numbered
        # user's history as part of a channel update.
        bucket = self.data.get(chat_id)
        if bucket is None or self.peer_field(chat_id) != "peer_channel_id":
            self.set_local(chat_id, [msg])
        else:
            self._attach_messages(chat_id, [msg])
            for index, old in enumerate(bucket):
                if old.id == msg.id:
                    old._state = None
                    list.__setitem__(bucket, index, msg)
                    break
            else:
                list.append(bucket, msg)
        self._state._sync_message(msg)

    def __setitem__(self, key: int, item: Iterable[MockMessage] | None) -> None:
        cid = int(key)
        self.set_local(cid, item or ())
        self._state._sync_messages_for_chat(cid)

    def __delitem__(self, key: int) -> None:
        self.data.pop(key).detach()
        self._state._sync_messages_for_chat(key)
        self._peer_fields.pop(key, None)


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
        out["media_kind"] = (
            "text" if out.get("rpc") == "messages.sendMessage" else "document"
        )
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
        self._detach_models()
        self._populate_local_defaults()

    def _detach_models(self) -> None:
        for f in self.files.values():
            f._state = None
        self.files.clear()
        self.channels.reset_local()
        self.messages.reset_local()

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
        # The participants endpoint upserts the users itself. Posting an
        # old self entry to /seed/user would change the login identity.
        payload: dict[str, Any] = {"channel_id": int(ch.id), "replace": True}
        for name, bucket in (
            ("participants", ch.participants),
            ("admins", ch.admins),
            ("kicked", ch.kicked),
            ("banned", ch.banned),
            ("bots", ch.bots),
        ):
            if bucket is not None:
                payload[name] = [
                    {**u.to_dict(), "is_self": u.id == self._self_user.id}
                    for u in bucket
                ]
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

    def _sync_messages_for_file(
        self, f: MockFile, *, batch_chat: int | None = None
    ) -> None:
        for chat_id, msgs in self.messages.items():
            if chat_id == batch_chat:
                continue
            for msg in msgs:
                if msg.file is not None and msg.file.file_id == f.file_id:
                    object.__setattr__(msg, "file", f)
                    self._sync_message(msg)

    def _bind_file(self, f: MockFile, *, batch_chat: int | None = None) -> None:
        previous = self.files.get(f.file_id)
        if previous is f:
            return
        if previous is not None:
            previous._state = None
        f._state = self
        self.files[f.file_id] = f
        self._sync_file(f)
        if previous is not None:
            self._sync_messages_for_file(f, batch_chat=batch_chat)

    def _sync_message(self, msg: MockMessage) -> None:
        if msg.file is not None:
            self._bind_file(msg.file)
        self._http.post("/v1/seed/message", msg.to_dict())

    def _sync_messages_for_chat(self, chat_id: int) -> None:
        messages = self.messages.get(chat_id, [])
        # The server keeps the last entry for each message in a typed history.
        # Mirror that choice locally without triggering another list callback.
        by_id = {
            (m.peer_channel_id, m.peer_user_id, m.id): i for i, m in enumerate(messages)
        }
        if len(by_id) != len(messages):
            kept = [messages[i] for i in sorted(by_id.values())]
            list.__setitem__(messages, slice(None), kept)
        # Resolve the whole batch before rebinding existing file IDs. Otherwise
        # an earlier definition can rewrite a later one while it is still pending.
        files: dict[int, MockFile] = {}
        for msg in reversed(messages):
            if msg.file is not None:
                current = files.setdefault(msg.file.file_id, msg.file)
                object.__setattr__(msg, "file", current)
        for f in files.values():
            self._bind_file(f, batch_chat=chat_id)
        self._http.post(
            "/v1/seed/messages",
            {
                self.messages.peer_field(chat_id): chat_id,
                "messages": [msg.to_dict() for msg in messages],
            },
        )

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
        self._http.post("/v1/auth_config", {"self_user": user.to_dict()})

    @property
    def expected_phone_code(self) -> str:
        return self._expected_phone_code

    @expected_phone_code.setter
    def expected_phone_code(self, code: str) -> None:
        self._expected_phone_code = str(code)
        self._http.post(
            "/v1/auth_config", {"expected_phone_code": self._expected_phone_code}
        )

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
        self._bind_file(f)
        msg = MockMessage(
            id=msg_id,
            peer_channel_id=chat_id,
            peer_user_id=None,
            date=1700000100,
            text=f"File {f.file_name}",
            file=f,
        )
        self.messages.add_channel_message(chat_id, msg)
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
