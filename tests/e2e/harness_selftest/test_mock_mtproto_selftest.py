from __future__ import annotations

import gzip
import hashlib
import secrets
import socket
import struct
import time

import pytest
from harness.mock_mtproto import (
    DH_G,
    DH_PRIME,
    DH_PRIME_BYTES,
    TEST_P,
    TEST_Q,
    TL_ACCOUNT_FINISH_TAKEOUT_SESSION,
    TL_ACCOUNT_GET_PASSWORD,
    TL_ACCOUNT_INIT_TAKEOUT_SESSION,
    TL_ACCOUNT_PASSWORD,
    TL_ACCOUNT_TAKEOUT,
    TL_AUTH_AUTHORIZATION,
    TL_AUTH_CHECK_PASSWORD,
    TL_AUTH_EXPORT_AUTHORIZATION,
    TL_AUTH_EXPORT_LOGIN_TOKEN,
    TL_AUTH_EXPORTED_AUTHORIZATION,
    TL_AUTH_IMPORT_AUTHORIZATION,
    TL_AUTH_IMPORT_LOGIN_TOKEN,
    TL_AUTH_LOGIN_TOKEN,
    TL_AUTH_LOGIN_TOKEN_MIGRATE_TO,
    TL_AUTH_LOGIN_TOKEN_SUCCESS,
    TL_AUTH_SEND_CODE,
    TL_AUTH_SENT_CODE,
    TL_AUTH_SIGN_IN,
    TL_BOOL_TRUE,
    TL_CDN_CONFIG,
    TL_CHANNEL_FULL_L222,
    TL_CHANNEL_FULL_L234,
    TL_CHANNEL_L222,
    TL_CHANNEL_L234,
    TL_CHANNEL_PARTICIPANT,
    TL_CHANNEL_PARTICIPANT_L233,
    TL_CHANNEL_PARTICIPANTS_ADMINS,
    TL_CHANNEL_PARTICIPANTS_BANNED,
    TL_CHANNEL_PARTICIPANTS_BOTS,
    TL_CHANNEL_PARTICIPANTS_KICKED,
    TL_CHANNEL_PARTICIPANTS_RECENT,
    TL_CHANNEL_PARTICIPANTS_SEARCH,
    TL_CHANNELS_CHANNEL_PARTICIPANTS,
    TL_CHANNELS_GET_FORUM_TOPICS_LEGACY,
    TL_CHANNELS_GET_FULL_CHANNEL,
    TL_CHANNELS_GET_MESSAGES,
    TL_CHANNELS_GET_PARTICIPANTS,
    TL_CLIENT_DH_INNER_DATA,
    TL_CONFIG,
    TL_DH_GEN_OK,
    TL_DIALOG_L222,
    TL_DIALOG_L234,
    TL_DOCUMENT_ATTRIBUTE_FILENAME,
    TL_DOCUMENT_ATTRIBUTE_VIDEO,
    TL_FORUM_TOPIC_L222,
    TL_FORUM_TOPIC_L234,
    TL_GZIP_PACKED,
    TL_HELP_APP_CONFIG,
    TL_HELP_GET_APP_CONFIG,
    TL_HELP_GET_CDN_CONFIG,
    TL_HELP_GET_CONFIG,
    TL_INIT_CONNECTION,
    TL_INPUT_CHANNEL,
    TL_INPUT_CHECK_PASSWORD_SRP,
    TL_INPUT_DOCUMENT_FILE_LOCATION,
    TL_INPUT_FILE,
    TL_INPUT_MEDIA_UPLOADED_DOCUMENT,
    TL_INPUT_MEDIA_UPLOADED_PHOTO_L222,
    TL_INPUT_MEDIA_UPLOADED_PHOTO_L234,
    TL_INPUT_MESSAGE_ID,
    TL_INPUT_PEER_CHANNEL,
    TL_INPUT_REPLY_TO_MESSAGE_L222,
    TL_INPUT_REPLY_TO_MESSAGE_L234,
    TL_INPUT_SINGLE_MEDIA,
    TL_INPUT_USER,
    TL_INPUT_USER_EMPTY,
    TL_INPUT_USER_SELF,
    TL_INVOKE_WITH_LAYER,
    TL_INVOKE_WITH_TAKEOUT,
    TL_INVOKE_WITHOUT_UPDATES,
    TL_JSON_OBJECT,
    TL_MESSAGE_EMPTY,
    TL_MESSAGE_ENTITY_ITALIC,
    TL_MESSAGE_L222,
    TL_MESSAGE_L234,
    TL_MESSAGE_MEDIA_PHOTO_L222,
    TL_MESSAGE_MEDIA_PHOTO_L234,
    TL_MESSAGE_REPLY_HEADER_L222,
    TL_MESSAGE_REPLY_HEADER_L234,
    TL_MESSAGES_CHANNEL_MESSAGES,
    TL_MESSAGES_CHAT_FULL,
    TL_MESSAGES_DIALOGS_L222,
    TL_MESSAGES_DIALOGS_L234,
    TL_MESSAGES_FORUM_TOPICS,
    TL_MESSAGES_FORWARD_MESSAGES,
    TL_MESSAGES_GET_DIALOGS,
    TL_MESSAGES_GET_FORUM_TOPICS,
    TL_MESSAGES_GET_FORUM_TOPICS_BY_ID,
    TL_MESSAGES_GET_HISTORY,
    TL_MESSAGES_GET_MESSAGES,
    TL_MESSAGES_GET_REPLIES,
    TL_MESSAGES_MESSAGES,
    TL_MESSAGES_SEND_MEDIA,
    TL_MESSAGES_SEND_MULTI_MEDIA,
    TL_NEW_SESSION_CREATED,
    TL_PASSWORD_KDF_ALGO_MODPOW,
    TL_PING,
    TL_PONG,
    TL_PQ_INNER_DATA_DC,
    TL_REQ_DH_PARAMS,
    TL_REQ_PQ_MULTI,
    TL_RES_PQ,
    TL_RPC_ERROR,
    TL_RPC_RESULT,
    TL_SECURE_PASSWORD_KDF_ALGO_UNKNOWN,
    TL_SERVER_DH_INNER_DATA,
    TL_SERVER_DH_PARAMS_OK,
    TL_SET_CLIENT_DH_PARAMS,
    TL_UPDATES,
    TL_UPLOAD_CDN_FILE,
    TL_UPLOAD_CDN_FILE_REUPLOAD_NEEDED,
    TL_UPLOAD_FILE,
    TL_UPLOAD_FILE_CDN_REDIRECT,
    TL_UPLOAD_GET_CDN_FILE,
    TL_UPLOAD_GET_FILE,
    TL_UPLOAD_REUPLOAD_CDN_FILE,
    TL_USER_L222,
    TL_USER_L234,
    TL_USERS_GET_USERS,
    TL_VECTOR,
    FaultRule,
    MockChannel,
    MockFile,
    MockForumTopic,
    MockMessage,
    MockUser,
    MultiDcMockCluster,
    RsaKeypair,
    TLReader,
    TLWriter,
    aes_ctr_decrypt,
    aes_ige_decrypt,
    aes_ige_encrypt,
    decrypt_mtproto_message,
    encrypt_mtproto_message,
    make_msg_id,
    rsa_pad_encrypt,
    temp_aes_keys,
)

pytestmark = pytest.mark.selftest


class _RawMtprotoClient:
    """Genuine MTProto 2.0 TCP test client (DH + AES-IGE + Abridged/Intermediate)."""

    def __init__(
        self,
        host: str,
        port: int,
        dc_id: int,
        rsa_pem: str,
        *,
        framing: str = "abridged",
        timeout: float = 5.0,
    ) -> None:
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.settimeout(timeout)
        self.dc_id = dc_id
        self.framing = framing
        self.rsa_key = self._load_pub(rsa_pem)
        self.auth_key: bytes = b""
        self.auth_key_id: int = 0
        self.server_salt: int = 0
        self.session_id: int = secrets.randbits(63)
        self._seq: int = 0
        self._pending_frames: list[bytes] = []
        self.server_msg_ids: list[int] = []

        if framing == "abridged":
            self.sock.sendall(b"\xef")
        elif framing == "intermediate":
            self.sock.sendall(b"\xee\xee\xee\xee")
        else:
            raise ValueError(f"Unsupported framing {framing!r}")

    @staticmethod
    def _load_pub(pem: str) -> RsaKeypair:
        from cryptography.hazmat.primitives import serialization

        pub = serialization.load_pem_public_key(pem.encode("ascii"))
        nums = pub.public_numbers()  # type: ignore[union-attr]
        n_b = nums.n.to_bytes((nums.n.bit_length() + 7) // 8, "big")
        e_b = nums.e.to_bytes((nums.e.bit_length() + 7) // 8, "big")
        from harness.mock_mtproto import tl_encode_bytes

        tl_pub = tl_encode_bytes(n_b) + tl_encode_bytes(e_b)
        fp = int.from_bytes(hashlib.sha1(tl_pub).digest()[12:20], "little", signed=True)
        return RsaKeypair(
            private_key=None,  # type: ignore[arg-type]
            n=nums.n,
            e=nums.e,
            d=0,
            fingerprint=fp,
            public_pem=pem,
        )

    def close(self) -> None:
        self.sock.close()

    def _recv_exact(self, n: int) -> bytes:
        buf = bytearray()
        while len(buf) < n:
            chunk = self.sock.recv(n - len(buf))
            if not chunk:
                raise EOFError("Connection closed by mock server")
            buf.extend(chunk)
        return bytes(buf)

    def _send_frame(self, payload: bytes) -> None:
        if self.framing == "abridged":
            words = len(payload) // 4
            if words < 0x7F:
                hdr = bytes([words])
            else:
                hdr = b"\x7f" + words.to_bytes(3, "little")
            self.sock.sendall(hdr + payload)
        else:
            self.sock.sendall(struct.pack("<I", len(payload)) + payload)

    def _recv_frame(self) -> bytes:
        if self.framing == "abridged":
            b0 = self._recv_exact(1)[0]
            val = b0 & 0x7F
            words = val if val < 0x7F else int.from_bytes(self._recv_exact(3), "little")
            return self._recv_exact(words * 4)
        length = struct.unpack("<I", self._recv_exact(4))[0]
        return self._recv_exact(length)

    def do_dh_handshake(
        self,
        *,
        new_nonce: bytes | None = None,
        strip_leading_zero: bool | None = None,
    ) -> None:
        nonce = secrets.token_bytes(16)
        req1 = TLWriter().u32(TL_REQ_PQ_MULTI).int128(nonce).build()
        self._send_frame(struct.pack("<qqi", 0, make_msg_id("client"), len(req1)) + req1)

        env1 = self._recv_frame()
        r1 = TLReader(env1[20:])
        assert r1.u32() == TL_RES_PQ
        assert r1.int128() == nonce
        server_nonce = r1.int128()
        pq = r1.bytes()
        fps = r1.vector(lambda rr: rr.i64())
        assert self.rsa_key.fingerprint in fps
        assert int.from_bytes(pq, "big") == TEST_P * TEST_Q

        if new_nonce is None:
            new_nonce = secrets.token_bytes(32)
        if strip_leading_zero is None:
            strip_leading_zero = self.framing == "intermediate"
        pq_inner = (
            TLWriter()
            .u32(TL_PQ_INNER_DATA_DC)
            .bytes(pq)
            .bytes(TEST_P.to_bytes(4, "big"))
            .bytes(TEST_Q.to_bytes(4, "big"))
            .int128(nonce)
            .int128(server_nonce)
            .int256(new_nonce)
            .i32(self.dc_id)
            .build()
        )
        enc_pq = rsa_pad_encrypt(pq_inner, self.rsa_key)
        req2 = (
            TLWriter()
            .u32(TL_REQ_DH_PARAMS)
            .int128(nonce)
            .int128(server_nonce)
            .bytes(TEST_P.to_bytes(4, "big"))
            .bytes(TEST_Q.to_bytes(4, "big"))
            .i64(self.rsa_key.fingerprint)
            .bytes(enc_pq)
            .build()
        )
        self._send_frame(struct.pack("<qqi", 0, make_msg_id("client"), len(req2)) + req2)

        env2 = self._recv_frame()
        r2 = TLReader(env2[20:])
        assert r2.u32() == TL_SERVER_DH_PARAMS_OK
        assert r2.int128() == nonce
        assert r2.int128() == server_nonce
        enc_answer = r2.bytes()

        tmp_key, tmp_iv = temp_aes_keys(
            new_nonce, server_nonce, strip_leading_zero=strip_leading_zero
        )
        dec_answer = aes_ige_decrypt(enc_answer, tmp_key, tmp_iv)
        sr = TLReader(dec_answer[20:])
        assert sr.u32() == TL_SERVER_DH_INNER_DATA
        assert sr.int128() == nonce
        assert sr.int128() == server_nonce
        g = sr.i32()
        dh_prime_b = sr.bytes()
        g_a_b = sr.bytes()
        _srv_time = sr.i32()
        assert g == DH_G
        dh_prime = int.from_bytes(dh_prime_b, "big")
        assert dh_prime == DH_PRIME
        g_a = int.from_bytes(g_a_b, "big")

        b = secrets.randbelow(1 << 2048)
        g_b = pow(g, b, dh_prime)
        client_dh = (
            TLWriter()
            .u32(TL_CLIENT_DH_INNER_DATA)
            .int128(nonce)
            .int128(server_nonce)
            .i64(0)
            .bytes(g_b.to_bytes(256, "big"))
            .build()
        )
        inner_hash = hashlib.sha1(client_dh).digest() + client_dh
        pad = (16 - (len(inner_hash) % 16)) % 16
        inner_hash += secrets.token_bytes(pad)
        enc_cdh = aes_ige_encrypt(inner_hash, tmp_key, tmp_iv)
        req3 = (
            TLWriter()
            .u32(TL_SET_CLIENT_DH_PARAMS)
            .int128(nonce)
            .int128(server_nonce)
            .bytes(enc_cdh)
            .build()
        )
        self._send_frame(struct.pack("<qqi", 0, make_msg_id("client"), len(req3)) + req3)

        env3 = self._recv_frame()
        r3 = TLReader(env3[20:])
        assert r3.u32() == TL_DH_GEN_OK
        assert r3.int128() == nonce
        assert r3.int128() == server_nonce
        nh1 = r3.int128()

        self.auth_key = pow(g_a, b, dh_prime).to_bytes(256, "big")
        ak_sha1 = hashlib.sha1(self.auth_key).digest()
        self.auth_key_id = struct.unpack("<q", ak_sha1[12:20])[0]
        assert nh1 == hashlib.sha1(new_nonce + b"\x01" + ak_sha1[:8]).digest()[4:20]
        self.server_salt = struct.unpack(
            "<q", bytes(x ^ y for x, y in zip(new_nonce[:8], server_nonce[:8]))
        )[0]

    def rpc(self, body: bytes, *, content: bool = True) -> tuple[int, bytes]:
        msg_id = make_msg_id("client")
        if content:
            seq = self._seq * 2 + 1
            self._seq += 1
        else:
            seq = self._seq * 2
        frame = encrypt_mtproto_message(
            self.auth_key,
            self.server_salt,
            self.session_id,
            msg_id,
            seq,
            body,
            from_client=True,
        )
        self._send_frame(frame)

        while True:
            resp_raw = self._recv_frame()
            dec = decrypt_mtproto_message(self.auth_key, resp_raw, from_client=False)
            self.server_msg_ids.append(dec.msg_id)
            rr = TLReader(dec.payload)
            cid = rr.u32()
            if cid == TL_NEW_SESSION_CREATED:
                continue
            if cid == TL_PONG:
                return TL_PONG, dec.payload
            if cid == TL_RPC_RESULT:
                req_id = rr.i64()
                assert req_id == msg_id
                inner = rr.read_raw(rr.remaining())
                inner_cid = struct.unpack("<I", inner[:4])[0]
                return inner_cid, inner
            return cid, dec.payload


def _wrap_layer_init(layer: int, inner: bytes) -> bytes:
    init = (
        TLWriter()
        .u32(TL_INIT_CONNECTION)
        .u32(0)
        .i32(12345)
        .str("pytest")
        .str("macOS")
        .str("1.0")
        .str("en")
        .str("")
        .str("en")
        .raw(inner)
        .build()
    )
    return TLWriter().u32(TL_INVOKE_WITH_LAYER).i32(layer).raw(init).build()


def test_dh_abridged_and_intermediate_and_layer_switching() -> None:
    with MultiDcMockCluster() as cluster:
        # 1. Abridged + Layer 233 (grammers 0.12.0)
        c233 = _RawMtprotoClient(
            cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing="abridged"
        )
        try:
            c233.do_dh_handshake()
            cid, _body = c233.rpc(TLWriter().u32(TL_PING).i64(42).build(), content=False)
            assert cid == TL_PONG

            cid, _cfg = c233.rpc(_wrap_layer_init(233, TLWriter().u32(TL_HELP_GET_CONFIG).build()))
            assert cid == TL_CONFIG

            cid, app_cfg = c233.rpc(TLWriter().u32(TL_HELP_GET_APP_CONFIG).i32(0).build())
            assert cid == TL_HELP_APP_CONFIG
            assert TL_JSON_OBJECT.to_bytes(4, "little") in app_cfg

            cid, dlg = c233.rpc(
                TLWriter()
                .u32(TL_MESSAGES_GET_DIALOGS)
                .u32(0)
                .i32(0)
                .i32(0)
                .u32(0x7F3B18EA)
                .i32(20)
                .i64(0)
                .build()
            )
            assert cid == TL_MESSAGES_DIALOGS_L222
            # No flags word in Layer 233 messages.dialogs#15ba6c40: vector#1cb5c415 follows immediately
            assert struct.unpack_from("<II", dlg, 0) == (TL_MESSAGES_DIALOGS_L222, TL_VECTOR)
            assert TL_DIALOG_L234.to_bytes(4, "little") in dlg
            assert TL_CHANNEL_L234.to_bytes(4, "little") in dlg
            assert TL_USER_L234.to_bytes(4, "little") in dlg
            assert TL_MESSAGE_L234.to_bytes(4, "little") in dlg
        finally:
            c233.close()

        # 2. Abridged + Layer 234 (flagged messages.dialogs)
        c234 = _RawMtprotoClient(
            cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing="abridged"
        )
        try:
            c234.do_dh_handshake()
            cid, dlg = c234.rpc(
                _wrap_layer_init(
                    234,
                    TLWriter()
                    .u32(TL_MESSAGES_GET_DIALOGS)
                    .u32(0)
                    .i32(0)
                    .i32(0)
                    .u32(0x7F3B18EA)
                    .i32(20)
                    .i64(0)
                    .build(),
                )
            )
            assert cid == TL_MESSAGES_DIALOGS_L234
            assert TL_DIALOG_L234.to_bytes(4, "little") in dlg
            assert TL_CHANNEL_L234.to_bytes(4, "little") in dlg
            assert TL_USER_L234.to_bytes(4, "little") in dlg
            assert TL_MESSAGE_L234.to_bytes(4, "little") in dlg
        finally:
            c234.close()

        # 3. Intermediate + Layer 222 (gotd)
        c222 = _RawMtprotoClient(
            cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing="intermediate"
        )
        try:
            c222.do_dh_handshake()
            cid, dlg = c222.rpc(
                _wrap_layer_init(
                    222,
                    TLWriter()
                    .u32(TL_MESSAGES_GET_DIALOGS)
                    .u32(0)
                    .i32(0)
                    .i32(0)
                    .u32(0x7F3B18EA)
                    .i32(20)
                    .i64(0)
                    .build(),
                )
            )
            assert cid == TL_MESSAGES_DIALOGS_L222
            assert TL_DIALOG_L222.to_bytes(4, "little") in dlg
            assert TL_CHANNEL_L222.to_bytes(4, "little") in dlg
            assert TL_USER_L222.to_bytes(4, "little") in dlg
            assert TL_MESSAGE_L222.to_bytes(4, "little") in dlg
        finally:
            c222.close()


def test_auth_2fa_qr_and_dc_export_import() -> None:
    with MultiDcMockCluster() as cluster:
        cluster.state.require_2fa = True
        c1 = _RawMtprotoClient(
            cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing="abridged"
        )
        try:
            c1.do_dh_handshake()
            cid, _sc = c1.rpc(
                TLWriter()
                .u32(TL_AUTH_SEND_CODE)
                .str("+8613858528382")
                .i32(12345)
                .str("hash")
                .u32(0xAD253D78)
                .u32(0)
                .build()
            )
            assert cid == TL_AUTH_SENT_CODE

            cid, err = c1.rpc(
                TLWriter()
                .u32(TL_AUTH_SIGN_IN)
                .u32(1)
                .str("+8613858528382")
                .str("mock_code_hash")
                .str("12345")
                .build()
            )
            assert cid == TL_RPC_ERROR
            er = TLReader(err[4:])
            assert er.i32() == 401 and er.str() == "SESSION_PASSWORD_NEEDED"

            cid, pwd = c1.rpc(TLWriter().u32(TL_ACCOUNT_GET_PASSWORD).build())
            assert cid == TL_ACCOUNT_PASSWORD
            pr = TLReader(pwd)
            assert pr.u32() == TL_ACCOUNT_PASSWORD
            pwd_flags = pr.u32()
            assert pwd_flags == ((1 << 2) | (1 << 3))
            assert pr.u32() == TL_PASSWORD_KDF_ALGO_MODPOW
            assert pr.bytes() == cluster.state.srp_salt1
            assert pr.bytes() == cluster.state.srp_salt2
            assert pr.i32() == DH_G
            assert pr.bytes() == DH_PRIME_BYTES
            srp_b = pr.bytes()
            assert len(srp_b) == 256
            assert pr.i64() == 987654321
            assert pr.str() == "mock-hint"
            assert pr.u32() == TL_PASSWORD_KDF_ALGO_MODPOW
            assert pr.bytes() == cluster.state.srp_salt1
            assert pr.bytes() == cluster.state.srp_salt2
            assert pr.i32() == DH_G
            assert pr.bytes() == DH_PRIME_BYTES
            assert pr.u32() == TL_SECURE_PASSWORD_KDF_ALGO_UNKNOWN
            secure_random = pr.bytes()
            assert len(secure_random) == 32
            assert pr.remaining() == 0

            cid, _auth = c1.rpc(
                TLWriter()
                .u32(TL_AUTH_CHECK_PASSWORD)
                .u32(TL_INPUT_CHECK_PASSWORD_SRP)
                .i64(987654321)
                .bytes(b"\x01" * 256)
                .bytes(b"\x02" * 32)
                .build()
            )
            assert cid == TL_AUTH_AUTHORIZATION

            # QR login token polling (first returns token, second returns success)
            cid, _qr1 = c1.rpc(
                TLWriter()
                .u32(TL_AUTH_EXPORT_LOGIN_TOKEN)
                .i32(12345)
                .str("hash")
                .vector([], lambda w, x: None)
                .build()
            )
            assert cid == TL_AUTH_LOGIN_TOKEN
            cid, _qr2 = c1.rpc(
                TLWriter()
                .u32(TL_AUTH_EXPORT_LOGIN_TOKEN)
                .i32(12345)
                .str("hash")
                .vector([], lambda w, x: None)
                .build()
            )
            assert cid == TL_AUTH_LOGIN_TOKEN_SUCCESS

            # Export auth to DC2
            cid, exp = c1.rpc(TLWriter().u32(TL_AUTH_EXPORT_AUTHORIZATION).i32(2).build())
            assert cid == TL_AUTH_EXPORTED_AUTHORIZATION
            er2 = TLReader(exp[4:])
            uid = er2.i64()
            tok = er2.bytes()
        finally:
            c1.close()

        c2 = _RawMtprotoClient(
            cluster.host, cluster.dc2.port, 2, cluster.public_key_pem, framing="abridged"
        )
        try:
            c2.do_dh_handshake()
            cid, _imp = c2.rpc(
                TLWriter().u32(TL_AUTH_IMPORT_AUTHORIZATION).i64(uid).bytes(tok).build()
            )
            assert cid == TL_AUTH_AUTHORIZATION
        finally:
            c2.close()


def test_upload_get_file_alignment_cdn_takeout_and_session_isolation() -> None:
    with MultiDcMockCluster() as cluster:
        payload = bytes((i % 251) for i in range(1_200_000))
        mock_file = MockFile(
            file_id=5001,
            dc_id=2,
            data=payload,
            file_name="big.bin",
            cdn_enabled=True,
        )
        cluster.state.register_file(mock_file)

        # RPC connection on DC1
        c_rpc = _RawMtprotoClient(
            cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing="abridged"
        )
        # Media-only connection on DC2_MEDIA
        c_media = _RawMtprotoClient(
            cluster.host, cluster.dc2_media.port, 2, cluster.public_key_pem, framing="abridged"
        )
        # CDN connection on DC203 with distinct CDN RSA key
        c_cdn = _RawMtprotoClient(
            cluster.host, cluster.dc203_cdn.port, 203, cluster.cdn_public_key_pem, framing="abridged"
        )
        try:
            c_rpc.do_dh_handshake()
            c_media.do_dh_handshake()
            c_cdn.do_dh_handshake()

            # Check CDN config has distinct DC203 public key
            cid, cdn_cfg = c_rpc.rpc(TLWriter().u32(TL_HELP_GET_CDN_CONFIG).build())
            assert cid == TL_CDN_CONFIG
            assert cluster.cdn_public_key_pem.encode("ascii") in cdn_cfg

            def _get_file(offset: int, limit: int, flags: int = 0) -> tuple[int, bytes]:
                req = (
                    TLWriter()
                    .u32(TL_UPLOAD_GET_FILE)
                    .u32(flags)
                    .u32(TL_INPUT_DOCUMENT_FILE_LOCATION)
                    .i64(5001)
                    .i64(99998888)
                    .bytes(mock_file.file_reference)
                    .str("")
                    .i64(offset)
                    .i32(limit)
                    .build()
                )
                return c_media.rpc(TLWriter().u32(TL_INVOKE_WITHOUT_UPDATES).raw(req).build())

            # 1. Misaligned offset -> 400 OFFSET_INVALID
            cid, err = _get_file(1024, 524_288, flags=0)
            assert cid == TL_RPC_ERROR and b"OFFSET_INVALID" in err

            # 2. Crosses 1 MiB boundary -> 400 OFFSET_INVALID
            cid, err = _get_file(524_288, 1_048_576, flags=0)
            assert cid == TL_RPC_ERROR and b"OFFSET_INVALID" in err

            # 3. Invalid non-power-of-2 limit -> 400 LIMIT_INVALID
            cid, err = _get_file(0, 500_000, flags=0)
            assert cid == TL_RPC_ERROR and b"LIMIT_INVALID" in err

            # 4. Valid aligned read (non-CDN)
            cid, f_ok = _get_file(0, 524_288, flags=0)
            assert cid == TL_UPLOAD_FILE
            fr = TLReader(f_ok[4:])
            _ftype = fr.u32()
            _mtime = fr.i32()
            assert fr.bytes() == payload[:524_288]

            # 5. CDN redirect + reuploadNeeded + AES-256-CTR + FileHash verify
            cid, redir = _get_file(0, 524_288, flags=2)  # cdn_supported=True
            assert cid == TL_UPLOAD_FILE_CDN_REDIRECT
            rr = TLReader(redir[4:])
            cdn_dc = rr.i32()
            ftok = rr.bytes()
            ekey = rr.bytes()
            eiv = rr.bytes()
            fhashes = rr.vector(lambda r2: (r2.u32(), r2.i64(), r2.i32(), r2.bytes())[1:])
            assert cdn_dc == 203

            cluster.faults.inject_cdn_reupload_needed(times=1)
            cid, _cdn_res1 = c_cdn.rpc(
                TLWriter().u32(TL_UPLOAD_GET_CDN_FILE).bytes(ftok).i64(0).i32(131_072).build()
            )
            assert cid == TL_UPLOAD_CDN_FILE_REUPLOAD_NEEDED

            cid, _reup = c_rpc.rpc(
                TLWriter().u32(TL_UPLOAD_REUPLOAD_CDN_FILE).bytes(ftok).bytes(b"req_token_1").build()
            )
            assert cid != TL_RPC_ERROR

            cid, cdn_res2 = c_cdn.rpc(
                TLWriter().u32(TL_UPLOAD_GET_CDN_FILE).bytes(ftok).i64(0).i32(131_072).build()
            )
            assert cid == TL_UPLOAD_CDN_FILE
            enc_bytes = TLReader(cdn_res2[4:]).bytes()
            plain_chunk = aes_ctr_decrypt(enc_bytes, ekey, eiv, offset=0)
            assert plain_chunk == payload[:131_072]
            assert hashlib.sha256(plain_chunk).digest() == fhashes[0][2]

            # Verify corrupted CDN hash mode produces mismatch
            mock_file.cdn_corrupt_hash = True
            cid, bad_reup = c_rpc.rpc(
                TLWriter().u32(TL_UPLOAD_REUPLOAD_CDN_FILE).bytes(ftok).bytes(b"r").build()
            )
            br = TLReader(bad_reup)
            bad_hashes = br.vector(lambda r2: (r2.u32(), r2.i64(), r2.i32(), r2.bytes())[1:])
            assert hashlib.sha256(plain_chunk).digest() != bad_hashes[0][2]
            mock_file.cdn_corrupt_hash = False

            # 6. Takeout lifecycle + TAKEOUT_INIT_DELAY fault
            cluster.faults.inject_takeout_init_delay(seconds=2, times=1)
            init_req = TLWriter().u32(TL_ACCOUNT_INIT_TAKEOUT_SESSION).u32(1 << 5).i64(0).build()
            cid, terr = c_rpc.rpc(init_req)
            assert cid == TL_RPC_ERROR and b"TAKEOUT_INIT_DELAY_2" in terr

            cid, tok_res = c_rpc.rpc(init_req)
            assert cid == TL_ACCOUNT_TAKEOUT
            tid = TLReader(tok_res[4:]).i64()

            cid, _msgs = c_rpc.rpc(
                TLWriter()
                .u32(TL_INVOKE_WITH_TAKEOUT)
                .i64(tid)
                .u32(TL_MESSAGES_GET_MESSAGES)
                .vector([10], lambda w, i: w.u32(0xA676A322).i32(i))
                .build()
            )
            assert cid == TL_MESSAGES_MESSAGES

            cid, _fin = c_rpc.rpc(
                TLWriter()
                .u32(TL_INVOKE_WITH_TAKEOUT)
                .i64(tid)
                .u32(TL_ACCOUNT_FINISH_TAKEOUT_SESSION)
                .u32(1)
                .build()
            )
            assert cid == TL_BOOL_TRUE

            # Verify F04 media vs RPC session_id isolation
            assert cluster.state.has_isolated_media_sessions()
            assert any(e.is_media_only and e.rpc_name == "upload.getFile" for e in cluster.state.audit_log)
            assert any(e.takeout_id == tid for e in cluster.state.audit_log)
        finally:
            c_rpc.close()
            c_media.close()
            c_cdn.close()


def test_fault_injections_flood_fileref_migrate_admin_rst_and_stall() -> None:
    with MultiDcMockCluster() as cluster:
        mock_file = MockFile(file_id=6001, dc_id=1, data=b"A" * 8192, file_name="a.bin")
        cluster.state.register_file(mock_file)

        c = _RawMtprotoClient(
            cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing="abridged"
        )
        try:
            c.do_dh_handshake()

            def _get_file() -> tuple[int, bytes]:
                return c.rpc(
                    TLWriter()
                    .u32(TL_UPLOAD_GET_FILE)
                    .u32(0)
                    .u32(TL_INPUT_DOCUMENT_FILE_LOCATION)
                    .i64(6001)
                    .i64(99998888)
                    .bytes(mock_file.file_reference)
                    .str("")
                    .i64(0)
                    .i32(4096)
                    .build()
                )

            cluster.faults.inject_flood_wait("upload.getFile", seconds=3, times=1)
            cid, res = _get_file()
            assert cid == TL_RPC_ERROR and b"FLOOD_WAIT_3" in res

            cluster.faults.inject_flood_premium_wait("upload.getFile", seconds=5, times=1)
            cid, res = _get_file()
            assert cid == TL_RPC_ERROR and b"FLOOD_PREMIUM_WAIT_5" in res

            cluster.faults.inject_file_migrate(target_dc=4, times=1)
            cid, res = _get_file()
            assert cid == TL_RPC_ERROR and b"FILE_MIGRATE_4" in res

            cluster.faults.inject_file_reference_expired(times=1)
            cid, res = _get_file()
            assert cid == TL_RPC_ERROR and b"FILE_REFERENCE_EXPIRED" in res
            # Refresh via messages.getMessages
            cid, _msgs = c.rpc(
                TLWriter()
                .u32(TL_MESSAGES_GET_MESSAGES)
                .vector([11], lambda w, i: w.u32(0xA676A322).i32(i))
                .build()
            )
            assert cid == TL_MESSAGES_MESSAGES
            assert mock_file.file_reference == mock_file.refreshed_reference
            cid, _ok = _get_file()
            assert cid == TL_UPLOAD_FILE

            cluster.faults.inject_chat_admin_required(times=1)
            # Recent and Bots pass through without consuming the admin-scoped fault
            cid, _recent_ok = c.rpc(
                TLWriter()
                .u32(TL_CHANNELS_GET_PARTICIPANTS)
                .u32(0xF35AEC28)
                .i64(2001)
                .i64(222233334444)
                .u32(TL_CHANNEL_PARTICIPANTS_RECENT)
                .i32(0)
                .i32(100)
                .i64(0)
                .build()
            )
            assert cid == TL_CHANNELS_CHANNEL_PARTICIPANTS

            # Admins triggers CHAT_ADMIN_REQUIRED once and then recovers
            cid, res = c.rpc(
                TLWriter()
                .u32(TL_CHANNELS_GET_PARTICIPANTS)
                .u32(0xF35AEC28)
                .i64(2001)
                .i64(222233334444)
                .u32(TL_CHANNEL_PARTICIPANTS_ADMINS)
                .i32(0)
                .i32(100)
                .i64(0)
                .build()
            )
            assert cid == TL_RPC_ERROR and b"CHAT_ADMIN_REQUIRED" in res
            cid, _ok_parts = c.rpc(
                TLWriter()
                .u32(TL_CHANNELS_GET_PARTICIPANTS)
                .u32(0xF35AEC28)
                .i64(2001)
                .i64(222233334444)
                .u32(TL_CHANNEL_PARTICIPANTS_ADMINS)
                .i32(0)
                .i32(100)
                .i64(0)
                .build()
            )
            assert cid == TL_CHANNELS_CHANNEL_PARTICIPANTS

            # Stall test (0.3s delay)
            cluster.faults.inject_stall("help.getConfig", stall_seconds=0.3, times=1)
            cid, _cfg = c.rpc(TLWriter().u32(TL_HELP_GET_CONFIG).build())
            assert cid == TL_CONFIG

            # TCP RST test
            cluster.faults.inject_tcp_reset("help.getConfig", times=1)
            with pytest.raises(EOFError):
                c.rpc(TLWriter().u32(TL_HELP_GET_CONFIG).build())
        finally:
            c.close()


def test_gotd_leading_zero_new_nonce_nested_gzip_monotonic_msgid_and_dh_guard() -> None:
    with MultiDcMockCluster() as cluster:
        # 1. gotd-style Intermediate framing with new_nonce starting with 0x00
        lead_zero_nonce = b"\x00" + secrets.token_bytes(31)
        c_gotd = _RawMtprotoClient(
            cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing="intermediate"
        )
        try:
            c_gotd.do_dh_handshake(new_nonce=lead_zero_nonce, strip_leading_zero=True)

            # 2. Nested TL_GZIP_PACKED inside invokeWithLayer(initConnection(...))
            gz_cfg = (
                TLWriter()
                .u32(TL_GZIP_PACKED)
                .bytes(gzip.compress(TLWriter().u32(TL_HELP_GET_CONFIG).build()))
                .build()
            )
            cid, _cfg = c_gotd.rpc(_wrap_layer_init(222, gz_cfg))
            assert cid == TL_CONFIG

            # Also nested inside invokeWithoutUpdates(gzip_packed(...))
            cid, _cfg2 = c_gotd.rpc(
                TLWriter().u32(TL_INVOKE_WITHOUT_UPDATES).raw(gz_cfg).build()
            )
            assert cid == TL_CONFIG

            # 3. Verify server msg_ids (new_session_created + rpc_result + subsequent RPC) are strictly monotonic
            assert len(c_gotd.server_msg_ids) >= 3
            for prev_id, cur_id in zip(c_gotd.server_msg_ids, c_gotd.server_msg_ids[1:]):
                assert cur_id > prev_id
                assert cur_id % 4 == 1
        finally:
            c_gotd.close()

        # 4. Out-of-order set_client_DH_params before req_DH_params returns -404 cleanly (no KeyError)
        c_bad = _RawMtprotoClient(
            cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing="abridged"
        )
        try:
            bad_req = (
                TLWriter()
                .u32(TL_SET_CLIENT_DH_PARAMS)
                .int128(b"\x11" * 16)
                .int128(b"\x22" * 16)
                .bytes(b"\x33" * 64)
                .build()
            )
            c_bad._send_frame(struct.pack("<qqi", 0, make_msg_id("client"), len(bad_req)) + bad_req)
            err_frame = c_bad._recv_frame()
            assert len(err_frame) == 4
            assert struct.unpack("<i", err_frame)[0] == -404
        finally:
            c_bad.close()


def test_cluster_immediate_partial_handshake_and_active_conn_stop_race() -> None:
    # 1. Rapid connect + partial MTProto header bytes + immediate cluster.stop()
    for i in range(20):
        cluster = MultiDcMockCluster().start()
        target_port = cluster.dc1.port if i % 2 == 0 else cluster.dc2_media.port
        s = socket.create_connection((cluster.host, target_port), timeout=5)
        try:
            s.sendall(b"\xee\xee" if i % 2 == 0 else b"\xef\x05")
            t0 = time.monotonic()
            cluster.stop()
            elapsed = time.monotonic() - t0
            assert elapsed < 2.0, f"cluster.stop() took {elapsed:.3f}s on iter {i}"
            for srv in cluster._servers:
                assert len(srv._conn_tasks) == 0
        finally:
            s.close()

    # 2. Active authenticated session left open during cluster.stop()
    cluster2 = MultiDcMockCluster().start()
    c_open = _RawMtprotoClient(
        cluster2.host, cluster2.dc1.port, 1, cluster2.public_key_pem, framing="abridged"
    )
    try:
        c_open.do_dh_handshake()
        t0 = time.monotonic()
        cluster2.stop()
        assert time.monotonic() - t0 < 2.0
        for srv in cluster2._servers:
            assert len(srv._conn_tasks) == 0
    finally:
        c_open.close()


def _skip_tl_message_stub(r: TLReader) -> tuple[int, int]:
    """Read (cid, msg_id) from Message or MessageEmpty for selftest verification."""
    cid = r.u32()
    if cid == TL_MESSAGE_EMPTY:
        flags = r.u32()
        mid = r.i32()
        if flags & 1:
            _peer_cid = r.u32()
            _pid = r.i64()
        return cid, mid
    raise AssertionError(f"Unexpected message constructor 0x{cid:08x}")


def test_history_messages_replies_filtering_and_media_reply_serialization() -> None:
    with MultiDcMockCluster() as cluster:
        ch2 = MockChannel(id=2002, access_hash=99990002, title="Second", username="second")
        cluster.state.channels[2002] = ch2
        cluster.state.messages[2002] = [
            MockMessage(
                id=101,
                peer_channel_id=2002,
                peer_user_id=None,
                date=1700001000,
                text="ch2-old",
            ),
            MockMessage(
                id=102,
                peer_channel_id=2002,
                peer_user_id=None,
                date=1700002000,
                text="ch2-photo",
                file=MockFile(
                    file_id=7102,
                    dc_id=2,
                    data=b"\xff\xd8\xff\xd9",
                    file_name="pic.jpg",
                    mime_type="image/jpeg",
                    media_kind="photo",
                    width=800,
                    height=600,
                ),
            ),
            MockMessage(
                id=103,
                peer_channel_id=2002,
                peer_user_id=None,
                date=1700003000,
                text="ch2-video-reply",
                reply_to_msg_id=101,
                reply_to_top_id=100,
                forum_topic=True,
                file=MockFile(
                    file_id=7103,
                    dc_id=2,
                    data=b"\x00\x00\x00\x18ftypmp42",
                    file_name="clip.mp4",
                    mime_type="video/mp4",
                    media_kind="video",
                    width=1280,
                    height=720,
                    duration=4.5,
                ),
            ),
            MockMessage(
                id=104,
                peer_channel_id=2002,
                peer_user_id=None,
                date=1700004000,
                text="ch2-other-reply",
                reply_to_msg_id=102,
            ),
        ]

        for layer, framing, expected_rh, expected_photo in (
            (233, "abridged", TL_MESSAGE_REPLY_HEADER_L234, TL_MESSAGE_MEDIA_PHOTO_L234),
            (234, "abridged", TL_MESSAGE_REPLY_HEADER_L234, TL_MESSAGE_MEDIA_PHOTO_L234),
            (222, "intermediate", TL_MESSAGE_REPLY_HEADER_L222, TL_MESSAGE_MEDIA_PHOTO_L222),
        ):
            c = _RawMtprotoClient(
                cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing=framing
            )
            try:
                c.do_dh_handshake()
                # Set layer
                cid, _ = c.rpc(_wrap_layer_init(layer, TLWriter().u32(TL_HELP_GET_CONFIG).build()))
                assert cid == TL_CONFIG

                # 1. getHistory scoped to channel 2002 with offset_id & limit
                hist_req = (
                    TLWriter()
                    .u32(TL_MESSAGES_GET_HISTORY)
                    .u32(TL_INPUT_PEER_CHANNEL)
                    .i64(2002)
                    .i64(99990002)
                    .i32(104)  # offset_id -> strictly < 104 -> [103, 102, 101]
                    .i32(0)  # offset_date
                    .i32(0)  # add_offset
                    .i32(2)  # limit -> [103, 102]
                    .i32(0)  # max_id
                    .i32(101)  # min_id -> strictly > 101 -> [103, 102]
                    .i64(0)
                    .build()
                )
                cid, hist_raw = c.rpc(hist_req)
                assert cid == TL_MESSAGES_CHANNEL_MESSAGES
                assert b"ch2-video-reply" in hist_raw
                assert b"ch2-photo" in hist_raw
                assert b"ch2-old" not in hist_raw
                assert b"Hello from mock channel" not in hist_raw  # ch 2001 isolated
                assert expected_rh.to_bytes(4, "little") in hist_raw
                assert expected_photo.to_bytes(4, "little") in hist_raw
                assert TL_DOCUMENT_ATTRIBUTE_VIDEO.to_bytes(4, "little") in hist_raw
                # Verify reply_to_msg_id (101) precedes reply_to_top_id (100) after rh_cid + rh_flags
                rh_idx = hist_raw.index(expected_rh.to_bytes(4, "little"))
                rh_flags, r_msg_id, r_top_id = struct.unpack_from("<Iii", hist_raw, rh_idx + 4)
                assert rh_flags == ((1 << 4) | (1 << 1) | (1 << 3))
                assert r_msg_id == 101
                assert r_top_id == 100

                # 2. channels.getMessages with present + missing IDs emits TL_MESSAGE_EMPTY
                cmsg_req = (
                    TLWriter()
                    .u32(TL_CHANNELS_GET_MESSAGES)
                    .u32(TL_INPUT_CHANNEL)
                    .i64(2002)
                    .i64(99990002)
                    .vector([101, 9999], lambda w, mid: w.u32(TL_INPUT_MESSAGE_ID).i32(mid))
                    .build()
                )
                cid, cmsg_raw = c.rpc(cmsg_req)
                assert cid == TL_MESSAGES_CHANNEL_MESSAGES
                assert b"ch2-old" in cmsg_raw
                assert TL_MESSAGE_EMPTY.to_bytes(4, "little") in cmsg_raw

                # 3. messages.getMessages for missing ID emits TL_MESSAGE_EMPTY
                mmsg_req = (
                    TLWriter()
                    .u32(TL_MESSAGES_GET_MESSAGES)
                    .vector([9998], lambda w, mid: w.u32(TL_INPUT_MESSAGE_ID).i32(mid))
                    .build()
                )
                cid, mmsg_raw = c.rpc(mmsg_req)
                assert cid == TL_MESSAGES_MESSAGES
                mr = TLReader(mmsg_raw[4:])
                parsed_empty = mr.vector(_skip_tl_message_stub)
                assert parsed_empty == [(TL_MESSAGE_EMPTY, 9998)]

                # 4. messages.getReplies filters by reply_to_msg_id == 101
                rep_req = (
                    TLWriter()
                    .u32(TL_MESSAGES_GET_REPLIES)
                    .u32(TL_INPUT_PEER_CHANNEL)
                    .i64(2002)
                    .i64(99990002)
                    .i32(101)
                    .i32(0)
                    .i32(0)
                    .i32(0)
                    .i32(50)
                    .i32(0)
                    .i32(0)
                    .i64(0)
                    .build()
                )
                cid, rep_raw = c.rpc(rep_req)
                assert cid == TL_MESSAGES_CHANNEL_MESSAGES
                assert b"ch2-video-reply" in rep_raw
                assert b"ch2-other-reply" not in rep_raw
            finally:
                c.close()


def test_participants_full_channel_and_forum_topics_l222_and_l234() -> None:
    with MultiDcMockCluster() as cluster:
        u_mem = MockUser(id=1010, access_hash=10, first_name="Member", username="member10", is_self=False)
        u_bot = MockUser(id=1011, access_hash=11, first_name="Bot", username="helperbot", is_self=False, is_bot=True)
        u_adm = MockUser(id=1012, access_hash=12, first_name="Admin", username="admin12", is_self=False)
        u_kick = MockUser(id=1013, access_hash=13, first_name="Kicked", username="kicked13", is_self=False)
        u_ban = MockUser(id=1014, access_hash=14, first_name="Banned", username="banned14", is_self=False)
        discussion = MockChannel(id=2099, access_hash=99992099, title="Discussion", username="disc", megagroup=True, broadcast=False)
        forum = MockChannel(
            id=2050,
            access_hash=99992050,
            title="Forum",
            username="forum2050",
            megagroup=True,
            broadcast=False,
            forum=True,
            linked_chat_id=2099,
            participants=[u_mem, u_bot],
            admins=[u_adm],
            kicked=[u_kick],
            banned=[u_ban],
            topics=[
                MockForumTopic(id=1, title="General", top_message=1),
                MockForumTopic(id=2, title="Announcements", top_message=10, pinned=True),
                MockForumTopic(id=3, title="Help Desk", top_message=20, closed=True),
            ],
        )
        cluster.state.channels[2099] = discussion
        cluster.state.channels[2050] = forum

        for layer, framing, exp_cf, exp_ft, exp_cp in (
            (
                233,
                "abridged",
                TL_CHANNEL_FULL_L234,
                TL_FORUM_TOPIC_L234,
                TL_CHANNEL_PARTICIPANT_L233,
            ),
            (
                234,
                "abridged",
                TL_CHANNEL_FULL_L234,
                TL_FORUM_TOPIC_L234,
                TL_CHANNEL_PARTICIPANT_L233,
            ),
            (
                222,
                "intermediate",
                TL_CHANNEL_FULL_L222,
                TL_FORUM_TOPIC_L222,
                TL_CHANNEL_PARTICIPANT,
            ),
        ):
            c = _RawMtprotoClient(
                cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing=framing
            )
            try:
                c.do_dh_handshake()
                c.rpc(_wrap_layer_init(layer, TLWriter().u32(TL_HELP_GET_CONFIG).build()))

                # 1. channels.getParticipants: channel resolution, filter buckets, pagination
                def _get_parts(
                    flt_bytes: bytes,
                    offset: int = 0,
                    limit: int = 100,
                    ch_id: int = 2050,
                    client: _RawMtprotoClient = c,
                ) -> tuple[int, bytes]:
                    req = (
                        TLWriter()
                        .u32(TL_CHANNELS_GET_PARTICIPANTS)
                        .u32(TL_INPUT_CHANNEL)
                        .i64(ch_id)
                        .i64(99992050)
                        .raw(flt_bytes)
                        .i32(offset)
                        .i32(limit)
                        .i64(0)
                        .build()
                    )
                    return client.rpc(req)

                cid, bad_ch = _get_parts(TLWriter().u32(TL_CHANNEL_PARTICIPANTS_RECENT).build(), ch_id=999999)
                assert cid == TL_RPC_ERROR and b"CHANNEL_INVALID" in bad_ch

                cid, recent_p1 = _get_parts(TLWriter().u32(TL_CHANNEL_PARTICIPANTS_RECENT).build(), offset=1, limit=1)
                assert cid == TL_CHANNELS_CHANNEL_PARTICIPANTS
                pr = TLReader(recent_p1[4:])
                assert pr.i32() == 2  # total count == 2
                assert pr.u32() == TL_VECTOR
                assert pr.i32() == 1
                assert pr.u32() == exp_cp
                assert exp_cp.to_bytes(4, "little") in recent_p1
                assert b"helperbot" in recent_p1
                assert b"member10" not in recent_p1

                for flt_cid, expected_user, missing_user in (
                    (TL_CHANNEL_PARTICIPANTS_ADMINS, b"admin12", b"member10"),
                    (TL_CHANNEL_PARTICIPANTS_BOTS, b"helperbot", b"member10"),
                ):
                    cid, res = _get_parts(TLWriter().u32(flt_cid).build())
                    assert cid == TL_CHANNELS_CHANNEL_PARTICIPANTS
                    assert expected_user in res and missing_user not in res

                for flt_cid, q_str, expected_user in (
                    (TL_CHANNEL_PARTICIPANTS_KICKED, "", b"kicked13"),
                    (TL_CHANNEL_PARTICIPANTS_BANNED, "", b"banned14"),
                    (TL_CHANNEL_PARTICIPANTS_SEARCH, "member", b"member10"),
                ):
                    cid, res = _get_parts(TLWriter().u32(flt_cid).str(q_str).build())
                    assert cid == TL_CHANNELS_CHANNEL_PARTICIPANTS
                    assert expected_user in res

                # 2. channels.getFullChannel includes linked_chat_id + linked channel object
                cid, full_raw = c.rpc(
                    TLWriter()
                    .u32(TL_CHANNELS_GET_FULL_CHANNEL)
                    .u32(TL_INPUT_CHANNEL)
                    .i64(2050)
                    .i64(99992050)
                    .build()
                )
                assert cid == TL_MESSAGES_CHAT_FULL
                assert exp_cf.to_bytes(4, "little") in full_raw
                assert b"Discussion" in full_raw
                assert struct.pack("<q", 2099) in full_raw

                # 3. messages.getForumTopics + q filter + offset_topic + getForumTopicsByID + legacy alias
                cid, ft_raw = c.rpc(
                    TLWriter()
                    .u32(TL_MESSAGES_GET_FORUM_TOPICS)
                    .u32(0)
                    .u32(TL_INPUT_PEER_CHANNEL)
                    .i64(2050)
                    .i64(99992050)
                    .i32(0)
                    .i32(0)
                    .i32(3)  # offset_topic -> < 3 -> [2, 1]
                    .i32(1)  # limit -> [2]
                    .build()
                )
                assert cid == TL_MESSAGES_FORUM_TOPICS
                assert exp_ft.to_bytes(4, "little") in ft_raw
                assert b"Announcements" in ft_raw
                assert b"Help Desk" not in ft_raw and b"General" not in ft_raw

                cid, ft_q = c.rpc(
                    TLWriter()
                    .u32(TL_CHANNELS_GET_FORUM_TOPICS_LEGACY)
                    .u32(1)
                    .u32(TL_INPUT_PEER_CHANNEL)
                    .i64(2050)
                    .i64(99992050)
                    .str("help")
                    .i32(0)
                    .i32(0)
                    .i32(0)
                    .i32(10)
                    .build()
                )
                assert cid == TL_MESSAGES_FORUM_TOPICS
                assert b"Help Desk" in ft_q and b"Announcements" not in ft_q

                cid, ft_by_id = c.rpc(
                    TLWriter()
                    .u32(TL_MESSAGES_GET_FORUM_TOPICS_BY_ID)
                    .u32(TL_INPUT_PEER_CHANNEL)
                    .i64(2050)
                    .i64(99992050)
                    .vector([1, 3], lambda w, tid: w.i32(tid))
                    .build()
                )
                assert cid == TL_MESSAGES_FORUM_TOPICS
                assert b"General" in ft_by_id and b"Help Desk" in ft_by_id and b"Announcements" not in ft_by_id
            finally:
                c.close()


def test_forward_noforwards_send_media_metadata_takeout_fault_callback_and_auth() -> None:
    with MultiDcMockCluster() as cluster:
        # Verify dc_map_env includes TDL_TEST_CDN_PUBKEY
        env_map = cluster.dc_map_env()
        assert env_map["TDL_TEST_CDN_PUBKEY"] == cluster.cdn_public_key_pem

        # Add noforwards channel and message-level noforwards
        prot_ch = MockChannel(id=2070, access_hash=70, title="Protected", username="prot", noforwards=True)
        cluster.state.channels[2070] = prot_ch
        cluster.state.messages[2070] = [
            MockMessage(id=1, peer_channel_id=2070, peer_user_id=None, date=1700000001, text="locked")
        ]
        cluster.state.messages[2001].append(
            MockMessage(id=15, peer_channel_id=2001, peer_user_id=None, date=1700000015, text="msg-locked", noforwards=True)
        )

        # Verify require_2fa gates QR login when auth_key_id is unauthorized
        cluster.state.require_2fa = True
        cluster.state.qr_polls_before_success = 0
        c_qr = _RawMtprotoClient(
            cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing="abridged"
        )
        try:
            c_qr.do_dh_handshake()
            cid, qr_err = c_qr.rpc(
                TLWriter()
                .u32(TL_AUTH_EXPORT_LOGIN_TOKEN)
                .i32(12345)
                .str("hash")
                .vector([], lambda w, _x: None)
                .build()
            )
            assert cid == TL_RPC_ERROR and b"SESSION_PASSWORD_NEEDED" in qr_err

            cid, imp_err = c_qr.rpc(
                TLWriter().u32(TL_AUTH_IMPORT_LOGIN_TOKEN).bytes(b"qr_migrate_tok").build()
            )
            assert cid == TL_RPC_ERROR and b"SESSION_PASSWORD_NEEDED" in imp_err

            # After checkPassword, auth_key_id is authorized
            cid, _auth_ok = c_qr.rpc(
                TLWriter()
                .u32(TL_AUTH_CHECK_PASSWORD)
                .u32(TL_INPUT_CHECK_PASSWORD_SRP)
                .i64(987654321)
                .bytes(b"\x01" * 256)
                .bytes(b"\x02" * 32)
                .build()
            )
            assert cid == TL_AUTH_AUTHORIZATION
            cid, _qr_ok = c_qr.rpc(
                TLWriter()
                .u32(TL_AUTH_EXPORT_LOGIN_TOKEN)
                .i32(12345)
                .str("hash")
                .vector([], lambda w, _x: None)
                .build()
            )
            assert cid == TL_AUTH_LOGIN_TOKEN_SUCCESS

            # Export auth to DC2 and verify importAuthorization validation
            cid, exp = c_qr.rpc(TLWriter().u32(TL_AUTH_EXPORT_AUTHORIZATION).i32(2).build())
            assert cid == TL_AUTH_EXPORTED_AUTHORIZATION
            er = TLReader(exp[4:])
            uid = er.i64()
            tok = er.bytes()
        finally:
            c_qr.close()

        c_dc4 = _RawMtprotoClient(
            cluster.host, cluster.dc4.port, 4, cluster.public_key_pem, framing="abridged"
        )
        c_dc2 = _RawMtprotoClient(
            cluster.host, cluster.dc2.port, 2, cluster.public_key_pem, framing="abridged"
        )
        try:
            c_dc4.do_dh_handshake()
            cid, wrong_dc = c_dc4.rpc(
                TLWriter().u32(TL_AUTH_IMPORT_AUTHORIZATION).i64(uid).bytes(tok).build()
            )
            assert cid == TL_RPC_ERROR and b"AUTH_BYTES_INVALID" in wrong_dc

            c_dc2.do_dh_handshake()
            cid, bad_tok = c_dc2.rpc(
                TLWriter().u32(TL_AUTH_IMPORT_AUTHORIZATION).i64(uid).bytes(b"bad_bytes").build()
            )
            assert cid == TL_RPC_ERROR and b"AUTH_BYTES_INVALID" in bad_tok
            cid, _good_tok = c_dc2.rpc(
                TLWriter().u32(TL_AUTH_IMPORT_AUTHORIZATION).i64(uid).bytes(tok).build()
            )
            assert cid == TL_AUTH_AUTHORIZATION
        finally:
            c_dc4.close()
            c_dc2.close()

        c = _RawMtprotoClient(
            cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing="abridged"
        )
        try:
            c.do_dh_handshake()
            c.rpc(_wrap_layer_init(233, TLWriter().u32(TL_HELP_GET_CONFIG).build()))

            def _fwd(from_ch: int, msg_ids: list[int], to_ch: int = 2001, flags: int = 0) -> tuple[int, bytes]:
                w = (
                    TLWriter()
                    .u32(TL_MESSAGES_FORWARD_MESSAGES)
                    .u32(flags)
                    .u32(TL_INPUT_PEER_CHANNEL)
                    .i64(from_ch)
                    .i64(0)
                    .vector(msg_ids, lambda ww, mid: ww.i32(mid))
                    .vector([111 + i for i in range(len(msg_ids))], lambda ww, rid: ww.i64(rid))
                    .u32(TL_INPUT_PEER_CHANNEL)
                    .i64(to_ch)
                    .i64(0)
                )
                if flags & (1 << 22):
                    w.u32(TL_INPUT_REPLY_TO_MESSAGE_L234).u32(1).i32(77).i32(5)
                return c.rpc(w.build())

            # Auto-reject channel noforwards and message noforwards
            cid, err_ch = _fwd(2070, [1])
            assert cid == TL_RPC_ERROR and b"CHAT_FORWARDS_RESTRICTED" in err_ch
            cid, err_msg = _fwd(2001, [15])
            assert cid == TL_RPC_ERROR and b"CHAT_FORWARDS_RESTRICTED" in err_msg

            # FaultRule overrides noforwards and invokes on_trigger without deadlock
            cb_calls: list[dict[str, object]] = []

            def _on_trig(st, ctx):
                cb_calls.append(ctx)
                st.faults.clear()

            cluster.faults.add_rule(
                FaultRule(
                    rpc_name="messages.forwardMessages",
                    action="rpc_error",
                    error_code=420,
                    error_message="FLOOD_WAIT_2",
                    remaining=1,
                    on_trigger=_on_trig,
                )
            )
            cid, fault_res = _fwd(2070, [1])
            assert cid == TL_RPC_ERROR and b"FLOOD_WAIT_2" in fault_res
            assert len(cb_calls) == 1 and cb_calls[0]["rpc_name"] == "messages.forwardMessages"

            # Normal forward records destination peer_id, reply_to, silent, drop_author, drop_media_captions
            fwd_flags = (1 << 5) | (1 << 11) | (1 << 12) | (1 << 22)
            cid, _fwd_ok = _fwd(2001, [10], to_ch=2001, flags=fwd_flags)
            assert cid == TL_UPDATES
            rec_fwd = cluster.state.forwarded_messages[-1]
            assert rec_fwd["from_peer_id"] == 2001
            assert rec_fwd["to_peer_id"] == 2001
            assert rec_fwd["peer_id"] == 2001
            assert rec_fwd["reply_to_msg_id"] == 77
            assert rec_fwd["reply_to_top_id"] == 5
            assert rec_fwd["silent"] is True
            assert rec_fwd["drop_author"] is True
            assert rec_fwd["drop_media_captions"] is True

            # sendMedia & sendMultiMedia decode peer, reply_to, silent, captions, and entities
            sm_req = (
                TLWriter()
                .u32(TL_MESSAGES_SEND_MEDIA)
                .u32((1 << 0) | (1 << 3) | (1 << 5))
                .u32(TL_INPUT_PEER_CHANNEL)
                .i64(2001)
                .i64(0)
                .u32(TL_INPUT_REPLY_TO_MESSAGE_L234)
                .u32(1)
                .i32(55)
                .i32(9)
                .u32(TL_INPUT_MEDIA_UPLOADED_PHOTO_L234)
                .u32(0)
                .u32(TL_INPUT_FILE)
                .i64(9001)
                .i32(1)
                .str("p.jpg")
                .str("deadbeef")
                .str("photo caption")
                .i64(123456)
                .vector([(6, 7)], lambda ww, span: ww.u32(TL_MESSAGE_ENTITY_ITALIC).i32(span[0]).i32(span[1]))
                .build()
            )
            cid, _sm_ok = c.rpc(sm_req)
            assert cid == TL_UPDATES
            rec_sm = cluster.state.sent_media[-1]
            assert rec_sm["peer_id"] == 2001
            assert rec_sm["reply_to_msg_id"] == 55
            assert rec_sm["reply_to_top_id"] == 9
            assert rec_sm["silent"] is True
            assert rec_sm["caption"] == "photo caption"
            assert rec_sm["entities"] == [{"kind": "italic", "offset": 6, "length": 7}]
            assert rec_sm["media_kind"] == "photo"

            # sendMultiMedia (L222 photo + document)
            c.rpc(_wrap_layer_init(222, TLWriter().u32(TL_HELP_GET_CONFIG).build()))

            def _write_ism_photo(ww: TLWriter, cap: str) -> None:
                ww.u32(TL_INPUT_SINGLE_MEDIA).u32(0)
                ww.u32(TL_INPUT_MEDIA_UPLOADED_PHOTO_L222).u32(0)
                ww.u32(TL_INPUT_FILE).i64(9002).i32(1).str("a.jpg").str("abcd")
                ww.i64(777).str(cap)

            def _write_ism_doc(ww: TLWriter, cap: str) -> None:
                ww.u32(TL_INPUT_SINGLE_MEDIA).u32(0)
                ww.u32(TL_INPUT_MEDIA_UPLOADED_DOCUMENT).u32(0)
                ww.u32(TL_INPUT_FILE).i64(9003).i32(1).str("b.bin").str("ef01")
                ww.str("application/octet-stream")
                ww.vector(["b.bin"], lambda w2, fn: w2.u32(TL_DOCUMENT_ATTRIBUTE_FILENAME).str(fn))
                ww.i64(778).str(cap)

            smm_w = (
                TLWriter()
                .u32(TL_MESSAGES_SEND_MULTI_MEDIA)
                .u32((1 << 0) | (1 << 5))
                .u32(TL_INPUT_PEER_CHANNEL)
                .i64(2001)
                .i64(0)
                .u32(TL_INPUT_REPLY_TO_MESSAGE_L222)
                .u32(0)
                .i32(88)
                .u32(0x1CB5C415)
                .i32(2)
            )
            _write_ism_photo(smm_w, "cap1")
            _write_ism_doc(smm_w, "cap2")
            cid, _smm_ok = c.rpc(smm_w.build())
            assert cid == TL_UPDATES
            rec_smm = cluster.state.sent_media[-1]
            assert rec_smm["peer_id"] == 2001
            assert rec_smm["reply_to_msg_id"] == 88
            assert rec_smm["silent"] is True
            assert rec_smm["captions"] == ["cap1", "cap2"]
            assert len(rec_smm["msg_ids"]) == 2

            # sendMultiMedia with InputSingleMedia entities (flags bit 0)
            def _write_ism_photo_entities(ww: TLWriter, cap: str) -> None:
                ww.u32(TL_INPUT_SINGLE_MEDIA).u32(1 << 0)
                ww.u32(TL_INPUT_MEDIA_UPLOADED_PHOTO_L222).u32(0)
                ww.u32(TL_INPUT_FILE).i64(9004).i32(1).str("e.jpg").str("1234")
                ww.i64(779).str(cap)
                ww.vector(
                    [(0, 4)],
                    lambda w2, span: w2.u32(TL_MESSAGE_ENTITY_ITALIC).i32(span[0]).i32(span[1]),
                )

            smm_ent_w = (
                TLWriter()
                .u32(TL_MESSAGES_SEND_MULTI_MEDIA)
                .u32(0)
                .u32(TL_INPUT_PEER_CHANNEL)
                .i64(2001)
                .i64(0)
                .u32(0x1CB5C415)
                .i32(2)
            )
            _write_ism_photo_entities(smm_ent_w, "bold-ish")
            _write_ism_doc(smm_ent_w, "plain")
            cid, _smm_ent_ok = c.rpc(smm_ent_w.build())
            assert cid == TL_UPDATES
            rec_smm_ent = cluster.state.sent_media[-1]
            assert rec_smm_ent["captions"] == ["bold-ish", "plain"]
            assert rec_smm_ent["entities"] == [
                [{"kind": "italic", "offset": 0, "length": 4}],
                [],
            ]

            # Unwrapped account.finishTakeoutSession clears active_takeouts
            cid, tok_res = c.rpc(TLWriter().u32(TL_ACCOUNT_INIT_TAKEOUT_SESSION).u32(1 << 5).i64(0).build())
            assert cid == TL_ACCOUNT_TAKEOUT
            tid = TLReader(tok_res[4:]).i64()
            assert tid in cluster.state.active_takeouts
            cid, _fin_ok = c.rpc(TLWriter().u32(TL_ACCOUNT_FINISH_TAKEOUT_SESSION).u32(1).build())
            assert cid == TL_BOOL_TRUE
            assert tid not in cluster.state.active_takeouts

            # users.getUsers decodes InputUserEmpty, InputUserSelf, InputUser
            def _write_iu(ww: TLWriter, spec: tuple[str, int]) -> None:
                kind, uid = spec
                if kind == "empty":
                    ww.u32(TL_INPUT_USER_EMPTY)
                elif kind == "self":
                    ww.u32(TL_INPUT_USER_SELF)
                else:
                    ww.u32(TL_INPUT_USER).i64(uid).i64(0)

            gu_req = (
                TLWriter()
                .u32(TL_USERS_GET_USERS)
                .vector([("empty", 0), ("self", 0), ("user", 1001)], _write_iu)
                .build()
            )
            cid, gu_raw = c.rpc(gu_req)
            assert cid == TL_VECTOR
            gu_r = TLReader(gu_raw)
            assert gu_r.u32() == TL_VECTOR
            assert gu_r.i32() == 2
            assert gu_r.u32() == TL_USER_L222
        finally:
            c.close()


def test_qr_login_polls_before_migrate_dc_and_2fa() -> None:
    """Poll 1 must yield auth.loginToken before Poll 2 yields auth.loginTokenMigrateTo."""
    with MultiDcMockCluster() as cluster:
        cluster.state.qr_migrate_dc = 2
        cluster.state.qr_polls_before_success = 1
        cluster.state.require_2fa = True

        c1 = _RawMtprotoClient(
            cluster.host, cluster.dc1.port, 1, cluster.public_key_pem, framing="abridged"
        )
        c2 = _RawMtprotoClient(
            cluster.host, cluster.dc2.port, 2, cluster.public_key_pem, framing="abridged"
        )
        try:
            c1.do_dh_handshake()
            export_req = (
                TLWriter()
                .u32(TL_AUTH_EXPORT_LOGIN_TOKEN)
                .i32(12345)
                .str("hash")
                .vector([], lambda _w, _x: None)
                .build()
            )
            cid1, raw1 = c1.rpc(export_req)
            assert cid1 == TL_AUTH_LOGIN_TOKEN
            r1 = TLReader(raw1[4:])
            assert r1.i32() > 0
            assert r1.bytes() == b"qr_login_token_bytes"

            cid2, raw2 = c1.rpc(export_req)
            assert cid2 == TL_AUTH_LOGIN_TOKEN_MIGRATE_TO
            r2 = TLReader(raw2[4:])
            assert r2.i32() == 2
            migrate_tok = r2.bytes()
            assert migrate_tok == b"qr_migrate_tok"

            c2.do_dh_handshake()
            cid3, imp_err = c2.rpc(
                TLWriter().u32(TL_AUTH_IMPORT_LOGIN_TOKEN).bytes(migrate_tok).build()
            )
            assert cid3 == TL_RPC_ERROR and b"SESSION_PASSWORD_NEEDED" in imp_err
        finally:
            c1.close()
            c2.close()
