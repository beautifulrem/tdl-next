from __future__ import annotations

import asyncio
import hashlib
import secrets
import struct
import threading
import time
import zlib
from collections.abc import Callable
from dataclasses import dataclass, field
from typing import Any, Self

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import rsa
from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes

# Official Telegram 2048-bit test DH safe prime (g=3) from gotd/td/exchange/generator.go
DH_PRIME_HEX = (
    "C71CAEB9C6B1C9048E6C522F70F13F73980D40238E3E21C14934D037563D930F"
    "48198A0AA7C14058229493D22530F4DBFA336F6E0AC925139543AED44CCE7C37"
    "20FD51F69458705AC68CD4FE6B6B13ABDC9746512969328454F18FAF8C595F64"
    "2477FE96BB2A941D5BCD1D4AC8CC49880708FA9B378E3C4F3A9060BEE67CF9A4"
    "A4A695811051907E162753B56B0F6B410DBA74D8A84B2A14B3144E0EF1284754"
    "FD17ED950D5965B4B9DD46582DB1178D169C6BC465B0D6FF9CA3928FEF5B9AE4"
    "E418FC15E83EBEA0F87FA9FF5EED70050DED2849F47BF959D956850CE929851F"
    "0D8115F635B105EE2E4E15D04B2454BF6F4FADF034B10403119CD8E3B92FCC5B"
)
DH_PRIME = int(DH_PRIME_HEX, 16)
DH_PRIME_BYTES = DH_PRIME.to_bytes(256, "big")
DH_G = 3
TEST_PQ = 0x17ED48941A08F981
TEST_P = 0x494C553B
TEST_Q = 0x53911073

# Well-known TL constructors
TL_VECTOR = 0x1CB5C415
TL_BOOL_FALSE = 0xBC799737
TL_BOOL_TRUE = 0x997275B5

# MTProto core service constructors (mt.tl)
TL_REQ_PQ = 0x60469778
TL_REQ_PQ_MULTI = 0xBE7E8EF1
TL_RES_PQ = 0x05162463
TL_PQ_INNER_DATA = 0x83C95AEC
TL_PQ_INNER_DATA_DC = 0xA9F55F95
TL_PQ_INNER_DATA_TEMP_DC = 0x56FDDF88
TL_REQ_DH_PARAMS = 0xD712E4BE
TL_SERVER_DH_PARAMS_FAIL = 0x79CB045D
TL_SERVER_DH_PARAMS_OK = 0xD0E8075C
TL_SERVER_DH_INNER_DATA = 0xB5890DBA
TL_CLIENT_DH_INNER_DATA = 0x6643B654
TL_SET_CLIENT_DH_PARAMS = 0xF5045F1F
TL_DH_GEN_OK = 0x3BCBF734
TL_DH_GEN_RETRY = 0x46DC1FB9
TL_DH_GEN_FAIL = 0xA69DAE02

TL_RPC_RESULT = 0xF35C6D01
TL_RPC_ERROR = 0x2144CA19
TL_FUTURE_SALT = 0x0949D9DC
TL_FUTURE_SALTS = 0xAE500895
TL_GET_FUTURE_SALTS = 0xB921BD04
TL_PING = 0x7ABE77EC
TL_PING_DELAY_DISCONNECT = 0xF3427B8C
TL_PONG = 0x347773C5
TL_DESTROY_SESSION = 0xE7512126
TL_DESTROY_SESSION_OK = 0xE22045FC
TL_DESTROY_SESSION_NONE = 0x62D350C9
TL_NEW_SESSION_CREATED = 0x9EC20908
TL_MSG_CONTAINER = 0x73F1F8DC
TL_GZIP_PACKED = 0x3072CFA1
TL_MSGS_ACK = 0x62D6B459
TL_BAD_MSG_NOTIFICATION = 0xA7EFF811
TL_BAD_SERVER_SALT = 0xEDAB447B

# Wrappers
TL_INVOKE_WITH_LAYER = 0xDA9B0D0D
TL_INIT_CONNECTION = 0xC1CD5EA9
TL_INVOKE_WITHOUT_UPDATES = 0xBF9459B7
TL_INVOKE_WITH_TAKEOUT = 0xACA9FD2E
TL_INVOKE_AFTER_MSG = 0xCB9F372D
TL_INVOKE_AFTER_MSGS = 0x3DC4B4F0

# Telegram RPCs & Objects
TL_HELP_GET_CONFIG = 0xC4F9186B
TL_CONFIG = 0xCC1A241E
TL_DC_OPTION = 0x18B7A10D
TL_HELP_GET_APP_CONFIG = 0x61E3F854
TL_HELP_APP_CONFIG = 0xDD18782E
TL_HELP_APP_CONFIG_NOT_MODIFIED = 0x7CDE641D
TL_HELP_GET_CDN_CONFIG = 0x52029342
TL_CDN_CONFIG = 0x5725E40A
TL_CDN_PUBLIC_KEY = 0xC982EABA

TL_JSON_NULL = 0x3F6D7B68
TL_JSON_BOOL = 0xC7345E6A
TL_JSON_NUMBER = 0x2BE0DFA4
TL_JSON_STRING = 0xB71E767A
TL_JSON_ARRAY = 0xF7444763
TL_JSON_OBJECT = 0x99C1D49D
TL_JSON_OBJECT_VALUE = 0xC0DE1BD9

TL_AUTH_SEND_CODE = 0xA677244F
TL_AUTH_SENT_CODE = 0x5E002502
TL_AUTH_SENT_CODE_TYPE_SMS = 0xC000BBA2
TL_AUTH_CODE_TYPE_SMS = 0x72A3158C
TL_AUTH_SIGN_IN = 0x8D52A951
TL_AUTH_AUTHORIZATION = 0x2EA2C0D4
TL_ACCOUNT_GET_PASSWORD = 0x548A30F5
TL_ACCOUNT_PASSWORD = 0x957B50FB
TL_PASSWORD_KDF_ALGO_MODPOW = 0x3A912D4A
TL_SECURE_PASSWORD_KDF_ALGO_UNKNOWN = 0x004A8537
TL_AUTH_CHECK_PASSWORD = 0xD18B4D16
TL_INPUT_CHECK_PASSWORD_EMPTY = 0x9880F658
TL_INPUT_CHECK_PASSWORD_SRP = 0xD27FF082
TL_AUTH_EXPORT_LOGIN_TOKEN = 0xB7E085FE
TL_AUTH_LOGIN_TOKEN = 0x629F1980
TL_AUTH_LOGIN_TOKEN_MIGRATE_TO = 0x068E9916
TL_AUTH_LOGIN_TOKEN_SUCCESS = 0x390D5C5E
TL_AUTH_IMPORT_LOGIN_TOKEN = 0x95AC5CE4
TL_AUTH_LOG_OUT = 0x3E72BA19
TL_AUTH_LOGGED_OUT = 0xC3A2835F
TL_AUTH_EXPORT_AUTHORIZATION = 0xE5BFFFCD
TL_AUTH_EXPORTED_AUTHORIZATION = 0xB434E2B8
TL_AUTH_IMPORT_AUTHORIZATION = 0xA57A7DAD

TL_MESSAGES_GET_DIALOGS = 0xA0F4CB4F
TL_CHANNELS_GET_CHANNELS = 0x0A7F6BBB
TL_CHANNELS_GET_FULL_CHANNEL = 0x08736A09
TL_CHANNELS_GET_PARTICIPANTS = 0x77CED9D0
TL_MESSAGES_GET_HISTORY = 0x4423E6C5
TL_CHANNELS_GET_MESSAGES = 0xAD8C9A23
TL_MESSAGES_GET_MESSAGES = 0x63C66506
TL_CONTACTS_RESOLVE_USERNAME = 0x725AFBBC
TL_USERS_GET_USERS = 0x0D91A548
TL_INPUT_USER_EMPTY = 0xB98886CF
TL_INPUT_USER_SELF = 0xF7C1B13F
TL_INPUT_USER = 0xF21158C6
TL_INPUT_USER_FROM_MESSAGE = 0x1DA448E2
TL_CONTACTS_GET_BLOCKED = 0x9A868F80
TL_CONTACTS_BLOCKED = 0x0ADE1591
TL_CONTACTS_BLOCKED_SLICE = 0xE1664194
TL_PEER_BLOCKED = 0xE8FD8014
TL_MESSAGES_GET_REPLIES = 0x22DDD30C
TL_MESSAGES_GET_FORUM_TOPICS = 0x3BA47BFF
TL_MESSAGES_GET_FORUM_TOPICS_BY_ID = 0xAF0A4A08
TL_CHANNELS_GET_FORUM_TOPICS_LEGACY = 0x0DE560D1

TL_UPLOAD_GET_FILE = 0xBE5335BE
TL_UPLOAD_FILE = 0x096A18D5
TL_UPLOAD_FILE_CDN_REDIRECT = 0xF18CDA44
TL_UPLOAD_GET_CDN_FILE = 0x395F69DA
TL_UPLOAD_CDN_FILE = 0xA99FCA4F
TL_UPLOAD_CDN_FILE_REUPLOAD_NEEDED = 0xEEA8E46E
TL_UPLOAD_REUPLOAD_CDN_FILE = 0x9B2754A8
TL_UPLOAD_GET_CDN_FILE_HASHES = 0x91DC3F31
TL_FILE_HASH = 0xF39B035C
TL_STORAGE_FILE_PARTIAL = 0x40BC6F52
TL_STORAGE_FILE_MP4 = 0xB3CEA0E4

TL_UPLOAD_SAVE_FILE_PART = 0xB304A621
TL_UPLOAD_SAVE_BIG_FILE_PART = 0xDE7B673D
TL_MESSAGES_SEND_MESSAGE = 0xFEF48F62
TL_MESSAGES_SEND_MEDIA = 0x0330E77F
TL_MESSAGES_SEND_MULTI_MEDIA = 0x1BF89D74
TL_MESSAGES_FORWARD_MESSAGES = 0x13704A7C

TL_MESSAGE_ENTITY_UNKNOWN = 0xBB92BA95
TL_MESSAGE_ENTITY_MENTION = 0xFA04579D
TL_MESSAGE_ENTITY_HASHTAG = 0x6F635B0D
TL_MESSAGE_ENTITY_BOT_COMMAND = 0x6CEF8AC7
TL_MESSAGE_ENTITY_URL = 0x6ED02538
TL_MESSAGE_ENTITY_EMAIL = 0x64E475C2
TL_MESSAGE_ENTITY_PHONE = 0x9B69E34B
TL_MESSAGE_ENTITY_BOLD = 0xBD610BC9
TL_MESSAGE_ENTITY_ITALIC = 0x826F8B60
TL_MESSAGE_ENTITY_CODE = 0x28A20571
TL_MESSAGE_ENTITY_PRE = 0x73924BE0
TL_MESSAGE_ENTITY_TEXT_URL = 0x76A6D327
TL_MESSAGE_ENTITY_MENTION_NAME = 0xDC7B1140
TL_MESSAGE_ENTITY_UNDERLINE = 0x9C4E7E8B
TL_MESSAGE_ENTITY_STRIKE = 0xBF0693D4
TL_MESSAGE_ENTITY_BLOCKQUOTE = 0xF1CCAAAC
TL_MESSAGE_ENTITY_SPOILER = 0x32CA960F

TL_ACCOUNT_INIT_TAKEOUT_SESSION = 0x8EF3EAB0
TL_ACCOUNT_TAKEOUT = 0x4DBA4501
TL_ACCOUNT_FINISH_TAKEOUT_SESSION = 0x1D2652EE

# Layer 222 vs Layer 233/234 entity/response constructors
TL_USER_L222 = 0x31774388
TL_USER_L234 = 0xB1B8CC83
TL_CHANNEL_L222 = 0x1C32B11C
TL_CHANNEL_L234 = 0x7AD15240
TL_MESSAGE_L222 = 0x9CB490E9
TL_MESSAGE_L234 = 0x7600B9D3
TL_DIALOG_L222 = 0xD58A08C6
TL_DIALOG_L234 = 0xFC89F7F3
TL_MESSAGES_DIALOGS_L222 = 0x15BA6C40
TL_MESSAGES_DIALOGS_L234 = 0x2DFDD993
TL_MESSAGES_DIALOGS_SLICE_L222 = 0x71E094F3
TL_MESSAGES_DIALOGS_SLICE_L234 = 0xD1747044

TL_MESSAGES_CHATS = 0x64FF9FD5
TL_MESSAGES_CHAT_FULL = 0xE5D7D19C
TL_CHANNEL_FULL_L222 = 0xE4E0B29D
TL_CHANNEL_FULL_L234 = 0xC4C4DD40
TL_MESSAGES_MESSAGES = 0x1D73E7EA
TL_MESSAGES_MESSAGES_SLICE = 0x5F206716
TL_MESSAGES_CHANNEL_MESSAGES = 0xC776BA4E
TL_MESSAGE_EMPTY = 0x90A6CA84
TL_MESSAGE_REPLY_HEADER_L222 = 0x6917560B
TL_MESSAGE_REPLY_HEADER_L234 = 0xDDB5AB75
TL_MESSAGES_FORUM_TOPICS = 0x367617D3
TL_FORUM_TOPIC_L222 = 0xCDFF0ECA
TL_FORUM_TOPIC_L234 = 0xFCDAD815
TL_CHANNELS_CHANNEL_PARTICIPANTS = 0x9AB0FEAF
TL_CHANNEL_PARTICIPANT = 0xCB397619  # L222
TL_CHANNEL_PARTICIPANT_L233 = 0x1BD54456
TL_CHANNEL_PARTICIPANTS_RECENT = 0xDE3F3C79
TL_CHANNEL_PARTICIPANTS_ADMINS = 0xB4608969
TL_CHANNEL_PARTICIPANTS_KICKED = 0xA3B54985
TL_CHANNEL_PARTICIPANTS_BOTS = 0xB0D1865B
TL_CHANNEL_PARTICIPANTS_BANNED = 0x1427A5E1
TL_CHANNEL_PARTICIPANTS_SEARCH = 0x0656AC4B
TL_CHANNEL_PARTICIPANTS_CONTACTS = 0xBB6AE88D
TL_CHANNEL_PARTICIPANTS_MENTIONS = 0xE04B5CEB
TL_CONTACTS_RESOLVED_PEER = 0x7F077AD9
TL_UPDATES = 0x74AE4240
TL_UPDATE_MESSAGE_ID = 0x4E90BFD6
TL_UPDATE_NEW_MESSAGE = 0x1F2B0AFD

TL_PEER_USER = 0x59511722
TL_PEER_CHAT = 0x36C6019A
TL_PEER_CHANNEL = 0xA2A5371E
TL_INPUT_PEER_EMPTY = 0x7F3B18EA
TL_INPUT_PEER_SELF = 0x7DA07EC9
TL_INPUT_PEER_CHAT = 0x35A95CB9
TL_INPUT_PEER_USER = 0xDDE8A54C
TL_INPUT_PEER_CHANNEL = 0x27BCBBFC
TL_INPUT_PEER_USER_FROM_MSG = 0xA87B0A1C
TL_INPUT_PEER_CHANNEL_FROM_MSG = 0xBD2A0840
TL_INPUT_CHANNEL_EMPTY = 0xEE8C1E86
TL_INPUT_CHANNEL = 0xF35AEC28
TL_INPUT_CHANNEL_FROM_MSG = 0x5B934F9D
TL_INPUT_MESSAGE_ID = 0xA676A322
TL_INPUT_MESSAGE_REPLY_TO = 0xBAD88395
TL_INPUT_MESSAGE_PINNED = 0x86872538
TL_INPUT_MESSAGE_CALLBACK_QUERY = 0xACFA1A7E
TL_INPUT_REPLY_TO_MESSAGE_L222 = 0x869FBE10
TL_INPUT_REPLY_TO_MESSAGE_L234 = 0x75C1AD70
TL_INPUT_REPLY_TO_STORY = 0x5881323A
TL_INPUT_REPLY_TO_MONO_FORUM = 0x69D66C45
TL_INPUT_REPLY_TO_EPHEMERAL = 0x4119B95E
TL_INPUT_SINGLE_MEDIA = 0x1CC6E91F
TL_INPUT_MEDIA_EMPTY = 0x9664F57F
TL_INPUT_MEDIA_UPLOADED_DOCUMENT = 0x037C9330
TL_INPUT_MEDIA_UPLOADED_PHOTO_L222 = 0x1E287D04
TL_INPUT_MEDIA_UPLOADED_PHOTO_L234 = 0x7D8375DA
TL_INPUT_MEDIA_DOCUMENT = 0xA8763AB5
TL_INPUT_MEDIA_PHOTO_L222 = 0xB3BA0635
TL_INPUT_MEDIA_PHOTO_L234 = 0xE3AF4434
TL_INPUT_FILE = 0xF52FF27F
TL_INPUT_FILE_BIG = 0xFA4F0BB5
TL_INPUT_DOCUMENT_EMPTY = 0x72F0EAAE
TL_INPUT_DOCUMENT = 0x1ABFB575
TL_INPUT_PHOTO_EMPTY = 0x1CD7BF0D
TL_INPUT_PHOTO = 0x3BB3B94A
TL_INPUT_FILE_LOCATION = 0xDFDAABE1
TL_INPUT_DOCUMENT_FILE_LOCATION = 0xBAD07584
TL_INPUT_PHOTO_FILE_LOCATION = 0x40181FFE
TL_CHAT_PHOTO_EMPTY = 0x37C1011C
TL_PHOTO_EMPTY = 0x2331B22D
TL_PHOTO = 0xFB197A65
TL_PHOTO_SIZE = 0x75C78E60
TL_PEER_NOTIFY_SETTINGS = 0x99622C0C
TL_MESSAGE_MEDIA_DOCUMENT = 0x52D8CCD9
TL_MESSAGE_MEDIA_PHOTO_L222 = 0x695150D7
TL_MESSAGE_MEDIA_PHOTO_L234 = 0xE216EB63
TL_DOCUMENT = 0x8FD4C4D8
TL_DOCUMENT_ATTRIBUTE_FILENAME = 0x15590068
TL_DOCUMENT_ATTRIBUTE_VIDEO = 0x43C57C48
TL_DOCUMENT_ATTRIBUTE_IMAGE_SIZE = 0x6C37C15C
TL_DOCUMENT_ATTRIBUTE_ANIMATED = 0x11B58939
TL_DOCUMENT_ATTRIBUTE_STICKER = 0x6319D612
TL_DOCUMENT_ATTRIBUTE_AUDIO = 0x9852F9C6
TL_DOCUMENT_ATTRIBUTE_HAS_STICKERS = 0x9801D2F7
TL_DOCUMENT_ATTRIBUTE_CUSTOM_EMOJI = 0xFD149899


def _xor_bytes(a: bytes, b: bytes) -> bytes:
    return bytes(x ^ y for x, y in zip(a, b, strict=True))


_BLK_STRUCT = struct.Struct("<QQ")


def aes_ige_encrypt(plaintext: bytes, key: bytes, iv: bytes) -> bytes:
    if len(key) != 32 or len(iv) != 32:
        raise ValueError("AES-256-IGE requires 32-byte key and 32-byte iv")
    if len(plaintext) % 16 != 0:
        raise ValueError("AES-IGE plaintext length must be multiple of 16")
    ecb = Cipher(algorithms.AES(key), modes.ECB()).encryptor()
    blk = _BLK_STRUCT
    unpack_from = blk.unpack_from
    unpack = blk.unpack
    pack = blk.pack
    pack_into = blk.pack_into
    update = ecb.update
    c0, c1 = unpack_from(iv, 0)
    m0, m1 = unpack_from(iv, 16)
    out = bytearray(len(plaintext))
    for i in range(0, len(plaintext), 16):
        mi0, mi1 = unpack_from(plaintext, i)
        e0, e1 = unpack(update(pack(mi0 ^ c0, mi1 ^ c1)))
        ci0, ci1 = e0 ^ m0, e1 ^ m1
        pack_into(out, i, ci0, ci1)
        c0, c1 = ci0, ci1
        m0, m1 = mi0, mi1
    ecb.finalize()
    return bytes(out)


def aes_ige_decrypt(ciphertext: bytes, key: bytes, iv: bytes) -> bytes:
    if len(key) != 32 or len(iv) != 32:
        raise ValueError("AES-256-IGE requires 32-byte key and 32-byte iv")
    if len(ciphertext) % 16 != 0:
        raise ValueError("AES-IGE ciphertext length must be multiple of 16")
    ecb = Cipher(algorithms.AES(key), modes.ECB()).decryptor()
    blk = _BLK_STRUCT
    unpack_from = blk.unpack_from
    unpack = blk.unpack
    pack = blk.pack
    pack_into = blk.pack_into
    update = ecb.update
    c0, c1 = unpack_from(iv, 0)
    m0, m1 = unpack_from(iv, 16)
    out = bytearray(len(ciphertext))
    for i in range(0, len(ciphertext), 16):
        ci0, ci1 = unpack_from(ciphertext, i)
        d0, d1 = unpack(update(pack(ci0 ^ m0, ci1 ^ m1)))
        mi0, mi1 = d0 ^ c0, d1 ^ c1
        pack_into(out, i, mi0, mi1)
        c0, c1 = ci0, ci1
        m0, m1 = mi0, mi1
    ecb.finalize()
    return bytes(out)


def aes_ctr_encrypt(data: bytes, key: bytes, iv: bytes, offset: int = 0) -> bytes:
    if len(key) != 32 or len(iv) != 16:
        raise ValueError("AES-256-CTR requires 32-byte key and 16-byte iv")
    block_idx = offset // 16
    iv_chunk = iv[:12] + block_idx.to_bytes(4, "big")
    enc = Cipher(algorithms.AES(key), modes.CTR(iv_chunk)).encryptor()
    return enc.update(data) + enc.finalize()


def aes_ctr_decrypt(data: bytes, key: bytes, iv: bytes, offset: int = 0) -> bytes:
    return aes_ctr_encrypt(data, key, iv, offset=offset)


def tl_encode_bytes(data: bytes) -> bytes:
    n = len(data)
    if n <= 253:
        pad = (4 - (n + 1) % 4) % 4
        return bytes([n]) + data + b"\x00" * pad
    pad = (4 - (n + 4) % 4) % 4
    return b"\xfe" + n.to_bytes(3, "little") + data + b"\x00" * pad


class TLWriter:
    def __init__(self) -> None:
        self.buf = bytearray()

    def u32(self, v: int) -> TLWriter:
        self.buf.extend(struct.pack("<I", v & 0xFFFFFFFF))
        return self

    def i32(self, v: int) -> TLWriter:
        self.buf.extend(struct.pack("<i", v))
        return self

    def i64(self, v: int) -> TLWriter:
        self.buf.extend(struct.pack("<q", v))
        return self

    def u64(self, v: int) -> TLWriter:
        self.buf.extend(struct.pack("<Q", v & 0xFFFFFFFFFFFFFFFF))
        return self

    def f64(self, v: float) -> TLWriter:
        self.buf.extend(struct.pack("<d", v))
        return self

    def raw(self, data: bytes) -> TLWriter:
        self.buf.extend(data)
        return self

    def int128(self, data: bytes) -> TLWriter:
        if len(data) != 16:
            raise ValueError(f"Expected 16 bytes for int128, got {len(data)}")
        self.buf.extend(data)
        return self

    def int256(self, data: bytes) -> TLWriter:
        if len(data) != 32:
            raise ValueError(f"Expected 32 bytes for int256, got {len(data)}")
        self.buf.extend(data)
        return self

    def bytes(self, data: bytes) -> TLWriter:
        self.buf.extend(tl_encode_bytes(data))
        return self

    def str(self, text: str) -> TLWriter:
        return self.bytes(text.encode("utf-8"))

    def bool(self, val: bool) -> TLWriter:
        return self.u32(TL_BOOL_TRUE if val else TL_BOOL_FALSE)

    def vector(self, items: list[Any], fn: Callable[[TLWriter, Any], None]) -> TLWriter:
        self.u32(TL_VECTOR)
        self.i32(len(items))
        for item in items:
            fn(self, item)
        return self

    def bare_vector(self, items: list[Any], fn: Callable[[TLWriter, Any], None]) -> TLWriter:
        self.i32(len(items))
        for item in items:
            fn(self, item)
        return self

    def build(self) -> bytes:
        return bytes(self.buf)


class TLReader:
    def __init__(self, data: bytes, pos: int = 0) -> None:
        self.data = data
        self.pos = pos

    def remaining(self) -> int:
        return len(self.data) - self.pos

    def read_raw(self, n: int) -> bytes:
        if self.pos + n > len(self.data):
            raise ValueError(f"TLReader underflow: need {n} at {self.pos}, len={len(self.data)}")
        out = self.data[self.pos : self.pos + n]
        self.pos += n
        return out

    def u32(self) -> int:
        return struct.unpack("<I", self.read_raw(4))[0]

    def i32(self) -> int:
        return struct.unpack("<i", self.read_raw(4))[0]

    def i64(self) -> int:
        return struct.unpack("<q", self.read_raw(8))[0]

    def u64(self) -> int:
        return struct.unpack("<Q", self.read_raw(8))[0]

    def f64(self) -> float:
        return struct.unpack("<d", self.read_raw(8))[0]

    def int128(self) -> bytes:
        return self.read_raw(16)

    def int256(self) -> bytes:
        return self.read_raw(32)

    def bytes(self) -> bytes:
        first = self.read_raw(1)[0]
        if first <= 253:
            length = first
            hdr = 1
        elif first == 254:
            length = int.from_bytes(self.read_raw(3), "little")
            hdr = 4
        else:
            raise ValueError("Invalid TL bytes length prefix 0xff")
        val = self.read_raw(length)
        pad = (4 - (length + hdr) % 4) % 4
        if pad:
            self.read_raw(pad)
        return val

    def str(self) -> str:
        return self.bytes().decode("utf-8", errors="replace")

    def bool(self) -> bool:
        cid = self.u32()
        if cid == TL_BOOL_TRUE:
            return True
        if cid == TL_BOOL_FALSE:
            return False
        raise ValueError(f"Unexpected Bool constructor 0x{cid:08x}")

    def vector(self, fn: Callable[[TLReader], Any]) -> list[Any]:
        cid = self.u32()
        if cid != TL_VECTOR:
            raise ValueError(f"Expected Vector#1cb5c415, got 0x{cid:08x}")
        count = self.i32()
        return [fn(self) for _ in range(count)]


@dataclass(frozen=True)
class RsaKeypair:
    private_key: rsa.RSAPrivateKey
    n: int
    e: int
    d: int
    fingerprint: int
    public_pem: str

    @classmethod
    def generate(cls) -> RsaKeypair:
        priv = rsa.generate_private_key(public_exponent=65537, key_size=2048)
        nums = priv.private_numbers()
        pub_nums = nums.public_numbers
        n_bytes = pub_nums.n.to_bytes((pub_nums.n.bit_length() + 7) // 8, "big")
        e_bytes = pub_nums.e.to_bytes((pub_nums.e.bit_length() + 7) // 8, "big")
        tl_pub = tl_encode_bytes(n_bytes) + tl_encode_bytes(e_bytes)
        fp = int.from_bytes(hashlib.sha1(tl_pub).digest()[12:20], "little", signed=True)
        pem = priv.public_key().public_bytes(
            serialization.Encoding.PEM,
            serialization.PublicFormat.PKCS1,
        ).decode("ascii")
        return cls(
            private_key=priv,
            n=pub_nums.n,
            e=pub_nums.e,
            d=nums.d,
            fingerprint=fp,
            public_pem=pem,
        )


# Generate cached test keypairs once at import time (~40ms total)
_MAIN_RSA_KEY = RsaKeypair.generate()
_CDN_RSA_KEY = RsaKeypair.generate()


def rsa_pad_encrypt(data: bytes, rsa_key: RsaKeypair) -> bytes:
    """MTProto 2.0 RSA_PAD encryption (client -> server)."""
    if len(data) > 144:
        raise ValueError(f"PQInnerData too large for RSAPad: {len(data)} > 144")
    padding = secrets.token_bytes(192 - len(data))
    data_with_padding = data + padding
    data_pad_reversed = data_with_padding[::-1]

    while True:
        temp_key = secrets.token_bytes(32)
        h = hashlib.sha256(temp_key + data_with_padding).digest()
        data_with_hash = data_pad_reversed + h  # 224 bytes
        aes_encrypted = aes_ige_encrypt(data_with_hash, temp_key, b"\x00" * 32)
        temp_key_xor = _xor_bytes(temp_key, hashlib.sha256(aes_encrypted).digest())
        key_aes_encrypted = temp_key_xor + aes_encrypted  # 256 bytes
        m = int.from_bytes(key_aes_encrypted, "big")
        if m < rsa_key.n:
            c = pow(m, rsa_key.e, rsa_key.n)
            return c.to_bytes(256, "big")


def rsa_pad_decrypt(encrypted: bytes, rsa_key: RsaKeypair) -> bytes:
    """MTProto 2.0 RSA_PAD decryption (server-side)."""
    if len(encrypted) != 256:
        raise ValueError(f"Expected 256-byte RSA block, got {len(encrypted)}")
    c = int.from_bytes(encrypted, "big")
    m = pow(c, rsa_key.d, rsa_key.n)
    dec = m.to_bytes(256, "big")
    temp_key_xor = dec[:32]
    aes_encrypted = dec[32:]
    temp_key = _xor_bytes(temp_key_xor, hashlib.sha256(aes_encrypted).digest())
    data_with_hash = aes_ige_decrypt(aes_encrypted, temp_key, b"\x00" * 32)
    data_pad_reversed = data_with_hash[:192]
    digest = data_with_hash[192:]
    data_with_padding = data_pad_reversed[::-1]
    expected = hashlib.sha256(temp_key + data_with_padding).digest()
    if not secrets.compare_digest(digest, expected):
        raise ValueError("RSA_PAD SHA-256 verification failed")
    return data_with_padding


def temp_aes_keys(
    new_nonce: bytes,
    server_nonce: bytes,
    *,
    strip_leading_zero: bool = False,
) -> tuple[bytes, bytes]:
    nn = new_nonce.lstrip(b"\x00") or b"\x00" if strip_leading_zero else new_nonce
    sn = server_nonce.lstrip(b"\x00") or b"\x00" if strip_leading_zero else server_nonce
    s1 = hashlib.sha1(nn + sn).digest()
    s2 = hashlib.sha1(sn + nn).digest()
    s3 = hashlib.sha1(nn + nn).digest()
    key = s1 + s2[:12]
    iv = s2[12:20] + s3 + nn[:4]
    return key, iv


def mtproto_kdf(
    auth_key: bytes, msg_key: bytes, *, from_client: bool
) -> tuple[bytes, bytes]:
    x = 0 if from_client else 8
    sha256_a = hashlib.sha256(msg_key + auth_key[x : 36 + x]).digest()
    sha256_b = hashlib.sha256(auth_key[40 + x : 76 + x] + msg_key).digest()
    aes_key = sha256_a[:8] + sha256_b[8:24] + sha256_a[24:32]
    aes_iv = sha256_b[:8] + sha256_a[8:24] + sha256_b[24:32]
    return aes_key, aes_iv


def encrypt_mtproto_message(
    auth_key: bytes,
    salt: int,
    session_id: int,
    msg_id: int,
    seq_no: int,
    payload: bytes,
    *,
    from_client: bool,
) -> bytes:
    x = 0 if from_client else 8
    header = struct.pack("<qqqii", salt, session_id, msg_id, seq_no, len(payload))
    base_len = len(header) + len(payload)
    # Random padding 12..1024 bytes, total multiple of 16
    pad_len = 12 + ((16 - (base_len + 12) % 16) % 16)
    plaintext = header + payload + secrets.token_bytes(pad_len)
    msg_key = hashlib.sha256(auth_key[88 + x : 120 + x] + plaintext).digest()[8:24]
    aes_key, aes_iv = mtproto_kdf(auth_key, msg_key, from_client=from_client)
    encrypted = aes_ige_encrypt(plaintext, aes_key, aes_iv)
    auth_key_id = hashlib.sha1(auth_key).digest()[12:20]
    return auth_key_id + msg_key + encrypted


@dataclass(frozen=True)
class DecryptedMtprotoMessage:
    auth_key_id: int
    salt: int
    session_id: int
    msg_id: int
    seq_no: int
    payload: bytes


def decrypt_mtproto_message(
    auth_key: bytes,
    frame: bytes,
    *,
    from_client: bool,
) -> DecryptedMtprotoMessage:
    if len(frame) < 24 + 32 or (len(frame) - 24) % 16 != 0:
        raise ValueError(f"Invalid encrypted frame length: {len(frame)}")
    auth_key_id = struct.unpack("<q", frame[:8])[0]
    msg_key = frame[8:24]
    encrypted = frame[24:]
    aes_key, aes_iv = mtproto_kdf(auth_key, msg_key, from_client=from_client)
    plaintext = aes_ige_decrypt(encrypted, aes_key, aes_iv)

    x = 0 if from_client else 8
    expected_msg_key = hashlib.sha256(
        auth_key[88 + x : 120 + x] + plaintext
    ).digest()[8:24]
    if not secrets.compare_digest(msg_key, expected_msg_key):
        raise ValueError("MTProto 2.0 msg_key verification failed")

    salt, session_id, msg_id, seq_no, msg_len = struct.unpack("<qqqii", plaintext[:32])
    if msg_len < 0 or 32 + msg_len > len(plaintext):
        raise ValueError(f"Invalid inner msg_len={msg_len}")
    pad_len = len(plaintext) - (32 + msg_len)
    if pad_len < 12 or pad_len > 1024:
        raise ValueError(f"Invalid MTProto 2.0 padding length {pad_len}")
    payload = plaintext[32 : 32 + msg_len]
    return DecryptedMtprotoMessage(
        auth_key_id=auth_key_id,
        salt=salt,
        session_id=session_id,
        msg_id=msg_id,
        seq_no=seq_no,
        payload=payload,
    )


def make_msg_id(kind: str = "client", *, min_exclusive: int = 0) -> int:
    # yield: 0 client, 1 server RPC response, 3 server-initiated
    now_ns = time.time_ns()
    sec = now_ns // 1_000_000_000
    frac = int(((now_ns % 1_000_000_000) / 1_000_000_000) * (1 << 32))
    low = {"client": 0, "rpc": 1, "server": 3}[kind]
    candidate = ((sec << 32) | (frac & ~3) | low) & 0x7FFFFFFFFFFFFFFF
    if min_exclusive > 0 and candidate <= min_exclusive:
        candidate = (((min_exclusive - low) // 4 + 1) * 4 + low) & 0x7FFFFFFFFFFFFFFF
    return candidate


@dataclass
class FaultRule:
    rpc_name: str
    action: str  # "rpc_error", "cdn_reupload_needed", "tcp_reset", "stall"
    error_code: int = 420
    error_message: str = "FLOOD_WAIT_1"
    dc_id: int | None = None
    remaining: int | None = 1  # None = permanent
    stall_seconds: float = 5.0
    on_trigger: Callable[[MockClusterState, dict[str, Any]], None] | None = None
    participant_filters: tuple[int, ...] | None = None


class FaultInjector:
    """Programmatic fault injection controller for Mock MTProto cluster."""

    def __init__(self) -> None:
        self._rules: list[FaultRule] = []
        self._lock = threading.Lock()
        self.triggered_history: list[str] = []

    def add_rule(self, rule: FaultRule) -> None:
        with self._lock:
            self._rules.append(rule)

    def clear(self) -> None:
        with self._lock:
            self._rules.clear()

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

    def inject_file_migrate(self, target_dc: int, times: int = 1) -> None:
        self.add_rule(
            FaultRule(
                rpc_name="upload.getFile",
                action="rpc_error",
                error_code=303,
                error_message=f"FILE_MIGRATE_{target_dc}",
                remaining=times,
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
        filters: tuple[int, ...] | None = (
            TL_CHANNEL_PARTICIPANTS_ADMINS,
            TL_CHANNEL_PARTICIPANTS_KICKED,
            TL_CHANNEL_PARTICIPANTS_BANNED,
        ),
    ) -> None:
        self.add_rule(
            FaultRule(
                rpc_name="channels.getParticipants",
                action="rpc_error",
                error_code=403,
                error_message="CHAT_ADMIN_REQUIRED",
                remaining=times,
                participant_filters=filters,
            )
        )

    def inject_tcp_reset(self, rpc_name: str, *, dc_id: int | None = None, times: int = 1) -> None:
        self.add_rule(
            FaultRule(
                rpc_name=rpc_name,
                action="tcp_reset",
                dc_id=dc_id,
                remaining=times,
            )
        )

    def inject_stall(
        self, rpc_name: str, *, stall_seconds: float = 2.0, dc_id: int | None = None, times: int = 1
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

    def pop_matching(
        self,
        rpc_name: str,
        dc_id: int,
        *,
        participant_filter: int | None = None,
    ) -> FaultRule | None:
        with self._lock:
            for idx, rule in enumerate(self._rules):
                if rule.rpc_name not in (rpc_name, "*"):
                    continue
                if rule.dc_id is not None and rule.dc_id != dc_id:
                    continue
                if (
                    rule.participant_filters is not None
                    and participant_filter not in rule.participant_filters
                ):
                    continue
                if rule.remaining is not None:
                    rule.remaining -= 1
                    if rule.remaining <= 0:
                        self._rules.pop(idx)
                self.triggered_history.append(f"{rpc_name}@{dc_id}:{rule.action}:{rule.error_message}")
                return rule
        return None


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


@dataclass
class MockForumTopic:
    id: int
    title: str
    date: int = 1700000000
    icon_color: int = 0x6FB9F0
    top_message: int = 1
    closed: bool = False
    pinned: bool = False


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


@dataclass
class MockFile:
    file_id: int
    dc_id: int
    data: bytes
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


@dataclass
class MockMessage:
    id: int
    peer_channel_id: int | None
    peer_user_id: int | None
    date: int
    text: str
    file: MockFile | None = None
    grouped_id: int | None = None
    reply_to_msg_id: int | None = None
    noforwards: bool = False
    reply_to_top_id: int | None = None
    forum_topic: bool = False


@dataclass(frozen=True)
class AuditEntry:
    dc_id: int
    port: int
    is_media_only: bool
    auth_key_id: int
    session_id: int
    rpc_name: str
    takeout_id: int | None
    layer: int
    without_updates: bool


class MockClusterState:
    """Shared state across all DC endpoints in MultiDcMockCluster."""

    def __init__(self) -> None:
        self.faults = FaultInjector()
        self.auth_keys: dict[int, bytes] = {}  # auth_key_id -> 256B auth_key
        self.authorized_keys: set[int] = set()
        self.dc_ports: dict[tuple[int, bool], int] = {}  # (dc_id, is_media_only) -> port
        self.main_rsa = _MAIN_RSA_KEY
        self.cdn_rsa = _CDN_RSA_KEY
        self.audit_log: list[AuditEntry] = []
        # None = auto-detect (gotd strips leading zeros in TempAESKeys on Intermediate framing)
        self.gotd_strip_zero: bool | None = None

        self.self_user = MockUser()
        self.users: dict[int, MockUser] = {self.self_user.id: self.self_user}
        self.key_users: dict[int, MockUser] = {}  # auth_key_id -> MockUser
        self.channels: dict[int, MockChannel] = {}
        self.blocked_peers: list[tuple[str, int]] = []
        self.messages: dict[int, list[MockMessage]] = {}  # peer_id -> list[MockMessage]
        self.files: dict[int, MockFile] = {}
        self.cdn_tokens: dict[bytes, MockFile] = {}

        # Auth state
        self.expected_phone_code = "12345"
        self.require_2fa = False
        self.srp_salt1 = secrets.token_bytes(8)
        self.srp_salt2 = secrets.token_bytes(8)
        self.qr_polls_before_success = 1
        self._qr_poll_count = 0
        self.qr_migrate_dc: int | None = None
        self.exported_auths: dict[int, tuple[int, bytes]] = {}
        self.exported_auths_by_dc: dict[tuple[int, int], bytes] = {}

        # Takeout state
        self._next_takeout_id = 777001
        self.active_takeouts: set[int] = set()
        self.active_takeout_owners: dict[int, int] = {}  # takeout_id -> auth_key_id

        # Upload & forward tracking
        self.uploaded_parts: dict[int, dict[int, bytes]] = {}
        self.sent_media: list[dict[str, Any]] = []
        self.forwarded_messages: list[dict[str, Any]] = []
        self._next_msg_id = 5000

        # Seed default channel + message + sample file
        default_ch = MockChannel(
            id=2001,
            access_hash=222233334444,
            title="Test Channel 测试频道",
            username="testchannel",
            participants=[self.self_user],
        )
        self.channels[default_ch.id] = default_ch
        self.messages[default_ch.id] = [
            MockMessage(
                id=10,
                peer_channel_id=default_ch.id,
                peer_user_id=None,
                date=1700000000,
                text="Hello from mock channel",
            )
        ]

    def current_user(self, auth_key_id: int) -> MockUser:
        return self.key_users.get(auth_key_id, self.self_user)

    def register_file(self, f: MockFile, *, chat_id: int = 2001, msg_id: int = 11) -> MockMessage:
        self.files[f.file_id] = f
        if f.cdn_enabled:
            self.cdn_tokens[f.cdn_file_token] = f
        msg = MockMessage(
            id=msg_id,
            peer_channel_id=chat_id,
            peer_user_id=None,
            date=1700000100,
            text=f"File {f.file_name}",
            file=f,
        )
        self.messages.setdefault(chat_id, []).append(msg)
        return msg

    def rpc_session_ids(self, dc_id: int | None = None) -> set[int]:
        return {
            e.session_id
            for e in self.audit_log
            if not e.is_media_only
            and e.rpc_name
            not in (
                "help.getConfig",
                "upload.getFile",
                "upload.getCdnFile",
                "upload.saveFilePart",
                "upload.saveBigFilePart",
            )
            and (dc_id is None or e.dc_id == dc_id)
        }

    def media_session_ids(self, dc_id: int | None = None) -> set[int]:
        return {
            e.session_id
            for e in self.audit_log
            if e.rpc_name in ("upload.getFile", "upload.getCdnFile", "upload.saveFilePart", "upload.saveBigFilePart")
            and (dc_id is None or e.dc_id == dc_id)
        }

    def has_isolated_media_sessions(self) -> bool:
        media = self.media_session_ids()
        rpc = self.rpc_session_ids()
        return bool(media) and bool(rpc) and media.isdisjoint(rpc)


class _DcEndpointServer:
    """Single TCP MTProto 2.0 listener representing one DC (or media_only endpoint)."""

    def __init__(
        self,
        cluster: MockClusterState,
        dc_id: int,
        *,
        is_media_only: bool = False,
        is_cdn: bool = False,
        host: str = "127.0.0.1",
        port: int = 0,
    ) -> None:
        self.cluster = cluster
        self.dc_id = dc_id
        self.is_media_only = is_media_only
        self.is_cdn = is_cdn
        self.host = host
        self.requested_port = port
        self.port = 0
        self.rsa_key = cluster.cdn_rsa if is_cdn else cluster.main_rsa
        self._server: asyncio.Server | None = None
        self._conn_tasks: set[asyncio.Task[Any]] = set()
        self._closing: bool = False

    async def start(self) -> None:
        self._closing = False
        self._server = await asyncio.start_server(
            self._on_client, self.host, self.requested_port
        )
        self.port = int(self._server.sockets[0].getsockname()[1])
        if not self.is_cdn:
            self.cluster.dc_ports[(self.dc_id, self.is_media_only)] = self.port
        else:
            self.cluster.dc_ports[(self.dc_id, False)] = self.port

    def _on_client(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        if self._closing:
            writer.transport.abort()
            return
        task = asyncio.create_task(self._handle_conn(reader, writer))
        self._conn_tasks.add(task)
        task.add_done_callback(self._conn_tasks.discard)

    async def stop(self) -> None:
        if self._server is not None:
            self._closing = True
            loop = asyncio.get_running_loop()
            for sock in getattr(self._server, "sockets", None) or ():
                try:
                    loop.remove_reader(sock.fileno())
                except (NotImplementedError, ValueError, OSError):
                    pass
            await asyncio.sleep(0)
            self._server.close()
            self._server.abort_clients()
            for _ in range(3):
                tasks = list(self._conn_tasks)
                for t in tasks:
                    t.cancel()
                if tasks:
                    await asyncio.gather(*tasks, return_exceptions=True)
                await asyncio.sleep(0)
                if not self._conn_tasks:
                    break
            self._server.abort_clients()
            await self._server.wait_closed()
            self._server = None

    async def _detect_codec(
        self, reader: asyncio.StreamReader
    ) -> tuple[str, bytes]:
        b0 = await reader.readexactly(1)
        if b0 == b"\xef":
            return "abridged", b""
        rest3 = await reader.readexactly(3)
        head4 = b0 + rest3
        if head4 == b"\xee\xee\xee\xee":
            return "intermediate", b""
        if head4 == b"\xdd\xdd\xdd\xdd":
            return "padded_intermediate", b""
        return "full", head4

    async def _read_frame(
        self,
        reader: asyncio.StreamReader,
        codec: str,
        buffered: bytearray,
    ) -> tuple[bytes, bool]:
        async def _read_exact(n: int) -> bytes:
            if len(buffered) >= n:
                out = bytes(buffered[:n])
                del buffered[:n]
                return out
            need = n - len(buffered)
            tail = await reader.readexactly(need)
            out = bytes(buffered) + tail
            buffered.clear()
            return out

        if codec == "abridged":
            b0 = (await _read_exact(1))[0]
            quick_ack = (b0 & 0x80) != 0
            val = b0 & 0x7F
            if val < 0x7F:
                words = val
            else:
                words = int.from_bytes(await _read_exact(3), "little")
            byte_len = words * 4
            if byte_len <= 0 or byte_len > 16 * 1024 * 1024:
                raise ValueError(f"Invalid abridged length {byte_len}")
            return await _read_exact(byte_len), quick_ack

        if codec in ("intermediate", "padded_intermediate"):
            raw_len = struct.unpack("<I", await _read_exact(4))[0]
            quick_ack = (raw_len & 0x80000000) != 0
            byte_len = raw_len & 0x7FFFFFFF
            if byte_len <= 0 or byte_len > 16 * 1024 * 1024:
                raise ValueError(f"Invalid intermediate length {byte_len}")
            payload = await _read_exact(byte_len)
            if codec == "padded_intermediate":
                pad = len(payload) % 4
                if pad:
                    payload = payload[:-pad]
            return payload, quick_ack

        # Full framing: len(4B LE) + seqno(4B LE) + payload + crc32(4B LE)
        total_len = struct.unpack("<I", await _read_exact(4))[0]
        if total_len < 12 or total_len > 16 * 1024 * 1024:
            raise ValueError(f"Invalid full frame length {total_len}")
        rest = await _read_exact(total_len - 4)
        frame_wo_crc = struct.pack("<I", total_len) + rest[:-4]
        expected_crc = struct.unpack("<I", rest[-4:])[0]
        actual_crc = zlib.crc32(frame_wo_crc) & 0xFFFFFFFF
        if expected_crc != actual_crc:
            raise ValueError("Full framing CRC32 mismatch")
        return rest[4:-4], False

    def _encode_frame(
        self, codec: str, payload: bytes, tcp_seq: int
    ) -> bytes:
        if codec == "abridged":
            if len(payload) % 4 != 0:
                raise ValueError("Abridged payload must be 4-byte aligned")
            words = len(payload) // 4
            if words < 0x7F:
                return bytes([words]) + payload
            return b"\x7f" + words.to_bytes(3, "little") + payload
        if codec in ("intermediate", "padded_intermediate"):
            return struct.pack("<I", len(payload)) + payload
        # Full
        total_len = 12 + len(payload)
        body = struct.pack("<II", total_len, tcp_seq) + payload
        crc = zlib.crc32(body) & 0xFFFFFFFF
        return body + struct.pack("<I", crc)

    async def _send_transport_error(
        self, writer: asyncio.StreamWriter, codec: str, code: int, tcp_seq: int
    ) -> None:
        payload = struct.pack("<i", -abs(code))
        writer.write(self._encode_frame(codec, payload, tcp_seq))
        await writer.drain()

    async def _handle_conn(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        codec = "intermediate"
        server_tcp_seq = 0
        try:
            try:
                codec, initial = await self._detect_codec(reader)
            except (asyncio.IncompleteReadError, OSError):
                return

            buffered = bytearray(initial)
            # Per-connection DH exchange scratch state
            dh_state: dict[str, Any] = {}
            seen_sessions: set[int] = set()
            conn_state: dict[str, Any] = {
                "layer": 222,
                "server_seq": 0,
                "last_server_msg_id": 0,
            }

            while True:
                frame, quick_ack = await self._read_frame(reader, codec, buffered)
                if quick_ack:
                    ack_tok = (zlib.crc32(frame) & 0x7FFFFFFF) | 0x80000000
                    writer.write(struct.pack("<I", ack_tok))
                    await writer.drain()

                if len(frame) < 8:
                    await self._send_transport_error(writer, codec, 404, server_tcp_seq)
                    break

                auth_key_id = struct.unpack("<q", frame[:8])[0]
                if auth_key_id == 0:
                    if len(frame) < 20:
                        await self._send_transport_error(writer, codec, 404, server_tcp_seq)
                        break
                    _req_msg_id = struct.unpack("<q", frame[8:16])[0]
                    data_len = struct.unpack("<i", frame[16:20])[0]
                    body = frame[20 : 20 + data_len]
                    resp_body = self._handle_unencrypted(body, dh_state, codec=codec)
                    if isinstance(resp_body, int):
                        await self._send_transport_error(
                            writer, codec, resp_body, server_tcp_seq
                        )
                        server_tcp_seq += 1
                        break
                    srv_msg_id = make_msg_id(
                        "rpc", min_exclusive=conn_state["last_server_msg_id"]
                    )
                    conn_state["last_server_msg_id"] = srv_msg_id
                    envelope = (
                        struct.pack("<qqi", 0, srv_msg_id, len(resp_body))
                        + resp_body
                    )
                    writer.write(self._encode_frame(codec, envelope, server_tcp_seq))
                    server_tcp_seq += 1
                    await writer.drain()
                    continue

                auth_key = self.cluster.auth_keys.get(auth_key_id)
                if auth_key is None:
                    await self._send_transport_error(writer, codec, 404, server_tcp_seq)
                    server_tcp_seq += 1
                    break

                try:
                    msg = decrypt_mtproto_message(auth_key, frame, from_client=True)
                except ValueError:
                    await self._send_transport_error(writer, codec, 404, server_tcp_seq)
                    server_tcp_seq += 1
                    break

                responses: list[tuple[bytes, bool]] = []  # (payload, is_content)
                if msg.session_id not in seen_sessions:
                    seen_sessions.add(msg.session_id)
                    server_salt = dh_state.get("server_salt", msg.salt or 123456789)
                    new_sess = (
                        TLWriter()
                        .u32(TL_NEW_SESSION_CREATED)
                        .i64(msg.msg_id)
                        .i64(secrets.randbits(63))
                        .i64(server_salt)
                        .build()
                    )
                    responses.append((new_sess, False))

                reset_conn = await self._process_decrypted_payload(
                    msg.payload,
                    msg.msg_id,
                    msg.seq_no,
                    msg.session_id,
                    msg.auth_key_id,
                    conn_state,
                    responses,
                )
                if reset_conn:
                    writer.close()
                    break

                for resp_payload, is_content in responses:
                    if is_content:
                        seq_no = conn_state["server_seq"] * 2 + 1
                        conn_state["server_seq"] += 1
                    else:
                        seq_no = conn_state["server_seq"] * 2
                    srv_msg_id = make_msg_id(
                        "rpc", min_exclusive=conn_state["last_server_msg_id"]
                    )
                    conn_state["last_server_msg_id"] = srv_msg_id
                    enc = encrypt_mtproto_message(
                        auth_key,
                        msg.salt,
                        msg.session_id,
                        srv_msg_id,
                        seq_no,
                        resp_payload,
                        from_client=False,
                    )
                    writer.write(self._encode_frame(codec, enc, server_tcp_seq))
                    server_tcp_seq += 1
                if responses:
                    await writer.drain()
        except (
            asyncio.IncompleteReadError,
            ConnectionResetError,
            OSError,
            ValueError,
            asyncio.CancelledError,
        ):
            pass
        finally:
            try:
                if self._closing:
                    writer.transport.abort()
                else:
                    writer.close()
            except OSError:
                pass

    def _handle_unencrypted(
        self, body: bytes, dh_state: dict[str, Any], *, codec: str = "intermediate"
    ) -> bytes | int:
        r = TLReader(body)
        cid = r.u32()
        if cid in (TL_REQ_PQ_MULTI, TL_REQ_PQ):
            nonce = r.int128()
            while True:
                server_nonce = secrets.token_bytes(16)
                if server_nonce[0] != 0:
                    break
            dh_state["nonce"] = nonce
            dh_state["server_nonce"] = server_nonce
            pq_bytes = TEST_PQ.to_bytes(8, "big")
            return (
                TLWriter()
                .u32(TL_RES_PQ)
                .int128(nonce)
                .int128(server_nonce)
                .bytes(pq_bytes)
                .vector([self.rsa_key.fingerprint], lambda w, fp: w.i64(fp))
                .build()
            )

        if cid == TL_REQ_DH_PARAMS:
            nonce = r.int128()
            server_nonce = r.int128()
            _p = r.bytes()
            _q = r.bytes()
            fp = r.i64()
            encrypted_data = r.bytes()
            if fp != self.rsa_key.fingerprint:
                return 404
            try:
                padded = rsa_pad_decrypt(encrypted_data, self.rsa_key)
            except ValueError:
                return 404

            pr = TLReader(padded)
            pq_cid = pr.u32()
            if pq_cid not in (TL_PQ_INNER_DATA, TL_PQ_INNER_DATA_DC, TL_PQ_INNER_DATA_TEMP_DC):
                return 404
            _pq = pr.bytes()
            _pp = pr.bytes()
            _qq = pr.bytes()
            inner_nonce = pr.int128()
            inner_sn = pr.int128()
            new_nonce = pr.int256()
            if inner_nonce != nonce or inner_sn != server_nonce:
                return 404
            if pq_cid in (TL_PQ_INNER_DATA_DC, TL_PQ_INNER_DATA_TEMP_DC):
                req_dc = pr.i32()
                if req_dc != self.dc_id:
                    return 444

            dh_state["new_nonce"] = new_nonce
            # gotd/td uses big.Int.Bytes() (stripping leading 0x00) in TempAESKeys on Intermediate framing,
            # while standard/grammers clients keep fixed 32-byte new_nonce on Abridged framing.
            strip_zero = (
                self.cluster.gotd_strip_zero
                if self.cluster.gotd_strip_zero is not None
                else (codec == "intermediate")
            )
            dh_state["strip_zero"] = strip_zero
            tmp_key, tmp_iv = temp_aes_keys(
                new_nonce, server_nonce, strip_leading_zero=strip_zero
            )
            dh_state["tmp_key"] = tmp_key
            dh_state["tmp_iv"] = tmp_iv

            safety_min = 1 << (2048 - 64)
            safety_max = DH_PRIME - safety_min
            while True:
                a = secrets.randbelow(1 << 2048)
                g_a = pow(DH_G, a, DH_PRIME)
                if safety_min < g_a < safety_max:
                    break
            dh_state["a"] = a

            inner = (
                TLWriter()
                .u32(TL_SERVER_DH_INNER_DATA)
                .int128(nonce)
                .int128(server_nonce)
                .i32(DH_G)
                .bytes(DH_PRIME_BYTES)
                .bytes(g_a.to_bytes(256, "big"))
                .i32(int(time.time()))
                .build()
            )
            answer_hash = hashlib.sha1(inner).digest() + inner
            pad_len = (16 - (len(answer_hash) % 16)) % 16
            if pad_len:
                answer_hash += secrets.token_bytes(pad_len)
            enc_answer = aes_ige_encrypt(answer_hash, tmp_key, tmp_iv)
            return (
                TLWriter()
                .u32(TL_SERVER_DH_PARAMS_OK)
                .int128(nonce)
                .int128(server_nonce)
                .bytes(enc_answer)
                .build()
            )

        if cid == TL_SET_CLIENT_DH_PARAMS:
            nonce = r.int128()
            server_nonce = r.int128()
            enc_data = r.bytes()
            new_nonce = dh_state.get("new_nonce")
            a = dh_state.get("a")
            expected_sn = dh_state.get("server_nonce")
            expected_nonce = dh_state.get("nonce")
            if (
                new_nonce is None
                or a is None
                or expected_sn is None
                or expected_nonce is None
                or nonce != expected_nonce
                or server_nonce != expected_sn
            ):
                return 404

            pref_strip = bool(dh_state.get("strip_zero", codec == "intermediate"))
            plaintext: bytes | None = None
            for strip_z in (pref_strip, not pref_strip):
                k, iv = temp_aes_keys(new_nonce, server_nonce, strip_leading_zero=strip_z)
                try:
                    dec = aes_ige_decrypt(enc_data, k, iv)
                except ValueError:
                    continue
                sha_part = dec[:20]
                body_part = dec[20:]
                # Verify SHA1 prefix against trimmed payload (0..15 pad bytes)
                for trim in range(16):
                    cand = body_part[: len(body_part) - trim] if trim else body_part
                    if len(cand) >= 4 and hashlib.sha1(cand).digest() == sha_part:
                        plaintext = cand
                        break
                if plaintext is not None:
                    break
            if plaintext is None:
                return 404

            cr = TLReader(plaintext)
            if cr.u32() != TL_CLIENT_DH_INNER_DATA:
                return 404
            _c_nonce = cr.int128()
            _c_sn = cr.int128()
            _retry_id = cr.i64()
            g_b_bytes = cr.bytes()
            g_b = int.from_bytes(g_b_bytes, "big")
            safety_min = 1 << (2048 - 64)
            safety_max = DH_PRIME - safety_min
            if not (safety_min < g_b < safety_max):
                return 404

            auth_key_int = pow(g_b, a, DH_PRIME)
            auth_key = auth_key_int.to_bytes(256, "big")
            auth_key_sha1 = hashlib.sha1(auth_key).digest()
            auth_key_id = struct.unpack("<q", auth_key_sha1[12:20])[0]
            auth_key_aux = auth_key_sha1[:8]
            self.cluster.auth_keys[auth_key_id] = auth_key

            salt_bytes = _xor_bytes(new_nonce[:8], server_nonce[:8])
            dh_state["server_salt"] = struct.unpack("<q", salt_bytes)[0]

            new_nonce_hash1 = hashlib.sha1(new_nonce + b"\x01" + auth_key_aux).digest()[4:20]
            return (
                TLWriter()
                .u32(TL_DH_GEN_OK)
                .int128(nonce)
                .int128(server_nonce)
                .int128(new_nonce_hash1)
                .build()
            )

        return 404

    async def _process_decrypted_payload(
        self,
        payload: bytes,
        msg_id: int,
        seq_no: int,
        session_id: int,
        auth_key_id: int,
        conn_state: dict[str, Any],
        responses: list[tuple[bytes, bool]],
    ) -> bool:
        r = TLReader(payload)
        cid = r.u32()

        if cid == TL_GZIP_PACKED:
            packed = r.bytes()
            unpacked = zlib.decompress(packed, 16 + zlib.MAX_WBITS)
            return await self._process_decrypted_payload(
                unpacked, msg_id, seq_no, session_id, auth_key_id, conn_state, responses
            )

        if cid == TL_MSG_CONTAINER:
            count = r.i32()
            for _ in range(count):
                inner_msg_id = r.i64()
                inner_seq = r.i32()
                inner_len = r.i32()
                inner_body = r.read_raw(inner_len)
                reset = await self._process_decrypted_payload(
                    inner_body,
                    inner_msg_id,
                    inner_seq,
                    session_id,
                    auth_key_id,
                    conn_state,
                    responses,
                )
                if reset:
                    return True
            return False

        if cid == TL_MSGS_ACK:
            return False

        if cid in (TL_PING, TL_PING_DELAY_DISCONNECT):
            ping_id = r.i64()
            pong = TLWriter().u32(TL_PONG).i64(msg_id).i64(ping_id).build()
            responses.append((pong, False))
            return False

        if cid == TL_GET_FUTURE_SALTS:
            num = max(1, min(64, r.i32()))
            now = int(time.time())
            salts = [(now, now + 3600, secrets.randbits(63)) for _ in range(num)]
            resp = (
                TLWriter()
                .u32(TL_FUTURE_SALTS)
                .i64(msg_id)
                .i32(now)
                .bare_vector(
                    salts,
                    lambda w, s: w.i32(s[0]).i32(s[1]).i64(s[2]),
                )
                .build()
            )
            responses.append((resp, False))
            return False

        if cid == TL_DESTROY_SESSION:
            sid = r.i64()
            resp = TLWriter().u32(TL_DESTROY_SESSION_OK).i64(sid).build()
            responses.append((resp, False))
            return False

        # Content RPC (possibly wrapped in invoke*)
        takeout_id: int | None = None
        without_updates = False
        inner_payload = payload

        while True:
            ir = TLReader(inner_payload)
            icid = ir.u32()
            if icid == TL_INVOKE_WITH_LAYER:
                layer = ir.i32()
                conn_state["layer"] = layer
                inner_payload = ir.read_raw(ir.remaining())
            elif icid == TL_INIT_CONNECTION:
                flags = ir.u32()
                _api_id = ir.i32()
                _dev = ir.str()
                _sys = ir.str()
                _app = ir.str()
                _sys_lang = ir.str()
                _lang_pack = ir.str()
                _lang_code = ir.str()
                if flags & 1:
                    # InputClientProxy#75588b3f server:string port:int secret:flags.0?bytes
                    _pcid = ir.u32()
                    _pflags = ir.u32()
                    _psrv = ir.str()
                    _pport = ir.i32()
                    if _pflags & 1:
                        _psec = ir.bytes()
                if flags & 2:
                    self._skip_json_value(ir)
                inner_payload = ir.read_raw(ir.remaining())
            elif icid == TL_INVOKE_WITHOUT_UPDATES:
                without_updates = True
                inner_payload = ir.read_raw(ir.remaining())
            elif icid == TL_INVOKE_WITH_TAKEOUT:
                takeout_id = ir.i64()
                inner_payload = ir.read_raw(ir.remaining())
            elif icid == TL_INVOKE_AFTER_MSG:
                _dep = ir.i64()
                inner_payload = ir.read_raw(ir.remaining())
            elif icid == TL_INVOKE_AFTER_MSGS:
                _deps = ir.vector(lambda rr: rr.i64())
                inner_payload = ir.read_raw(ir.remaining())
            elif icid == TL_GZIP_PACKED:
                packed = ir.bytes()
                inner_payload = zlib.decompress(packed, 16 + zlib.MAX_WBITS)
            else:
                break

        _rpc_name, result_bytes, fault_action = await self._dispatch_rpc(
            inner_payload,
            session_id=session_id,
            auth_key_id=auth_key_id,
            layer=conn_state["layer"],
            takeout_id=takeout_id,
            without_updates=without_updates,
        )
        if fault_action == "tcp_reset":
            return True

        rpc_res = (
            TLWriter()
            .u32(TL_RPC_RESULT)
            .i64(msg_id)
            .raw(result_bytes)
            .build()
        )
        responses.append((rpc_res, True))
        return False

    def _skip_json_value(self, r: TLReader) -> None:
        cid = r.u32()
        if cid == TL_JSON_NULL:
            return
        if cid == TL_JSON_BOOL:
            r.bool()
        elif cid == TL_JSON_NUMBER:
            r.read_raw(8)
        elif cid == TL_JSON_STRING:
            r.str()
        elif cid == TL_JSON_ARRAY:
            r.vector(lambda rr: self._skip_json_value(rr))
        elif cid == TL_JSON_OBJECT:
            def _kv(rr: TLReader) -> None:
                _ov = rr.u32()
                _k = rr.str()
                self._skip_json_value(rr)
            r.vector(_kv)

    def _rpc_error(self, code: int, msg: str) -> bytes:
        return TLWriter().u32(TL_RPC_ERROR).i32(code).str(msg).build()

    def _write_user(self, w: TLWriter, u: MockUser, layer: int) -> None:
        cid = TL_USER_L234 if layer >= 233 else TL_USER_L222
        flags = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4)
        if u.is_self:
            flags |= 1 << 10
        if u.is_bot:
            flags |= 1 << 14
        w.u32(cid).u32(flags).u32(0)  # flags, flags2
        w.i64(u.id).i64(u.access_hash).str(u.first_name).str(u.last_name).str(u.username).str(u.phone)
        if u.is_bot:
            w.i32(1)  # bot_info_version

    def _write_channel(self, w: TLWriter, ch: MockChannel, layer: int) -> None:
        cid = TL_CHANNEL_L234 if layer >= 233 else TL_CHANNEL_L222
        flags = (1 << 13) | (1 << 6)
        if ch.broadcast:
            flags |= 1 << 5
        if ch.megagroup:
            flags |= 1 << 8
        if ch.noforwards:
            flags |= 1 << 27
        if ch.forum:
            flags |= 1 << 30
        w.u32(cid).u32(flags).u32(0)
        w.i64(ch.id).i64(ch.access_hash).str(ch.title).str(ch.username)
        w.u32(TL_CHAT_PHOTO_EMPTY).i32(1700000000)

    def _write_message_empty(
        self,
        w: TLWriter,
        msg_id: int,
        *,
        peer_channel_id: int | None = None,
        peer_user_id: int | None = None,
    ) -> None:
        flags = (1 << 0) if (peer_channel_id is not None or peer_user_id is not None) else 0
        w.u32(TL_MESSAGE_EMPTY).u32(flags).i32(msg_id)
        if peer_channel_id is not None:
            w.u32(TL_PEER_CHANNEL).i64(peer_channel_id)
        elif peer_user_id is not None:
            w.u32(TL_PEER_USER).i64(peer_user_id)

    def _write_message(self, w: TLWriter, m: MockMessage, layer: int) -> None:
        cid = TL_MESSAGE_L234 if layer >= 233 else TL_MESSAGE_L222
        flags = 0
        if m.reply_to_msg_id is not None:
            flags |= 1 << 3
        if m.file is not None:
            flags |= 1 << 9
        if m.grouped_id is not None:
            flags |= 1 << 17
        if m.noforwards:
            flags |= 1 << 26
        w.u32(cid).u32(flags).u32(0)
        w.i32(m.id)
        if m.peer_channel_id is not None:
            w.u32(TL_PEER_CHANNEL).i64(m.peer_channel_id)
        else:
            w.u32(TL_PEER_USER).i64(m.peer_user_id or self.cluster.self_user.id)
        if m.reply_to_msg_id is not None:
            rh_cid = (
                TL_MESSAGE_REPLY_HEADER_L234 if layer >= 233 else TL_MESSAGE_REPLY_HEADER_L222
            )
            rh_flags = 1 << 4
            if m.reply_to_top_id is not None:
                rh_flags |= 1 << 1
            if m.forum_topic:
                rh_flags |= 1 << 3
            w.u32(rh_cid).u32(rh_flags).i32(m.reply_to_msg_id)
            if m.reply_to_top_id is not None:
                w.i32(m.reply_to_top_id)
        w.i32(m.date).str(m.text)
        if m.file is not None:
            f = m.file
            ref = f.refreshed_reference if f.ref_expired else f.file_reference
            if f.media_kind == "photo":
                mp_cid = (
                    TL_MESSAGE_MEDIA_PHOTO_L234 if layer >= 233 else TL_MESSAGE_MEDIA_PHOTO_L222
                )
                w.u32(mp_cid).u32(1 << 0)  # photo present
                w.u32(TL_PHOTO).u32(0).i64(f.file_id).i64(99998888).bytes(ref).i32(m.date)
                pw = f.width or 640
                ph = f.height or 480
                w.vector(
                    [("w", pw, ph, len(f.data))],
                    lambda ww, sz: ww.u32(TL_PHOTO_SIZE).str(sz[0]).i32(sz[1]).i32(sz[2]).i32(sz[3]),
                )
                w.i32(f.dc_id)
            else:
                is_video = f.media_kind == "video" or f.duration > 0 or f.width > 0
                mmd_flags = 1 << 0
                if f.media_kind == "video":
                    mmd_flags |= 1 << 6
                w.u32(TL_MESSAGE_MEDIA_DOCUMENT).u32(mmd_flags)
                w.u32(TL_DOCUMENT).u32(0).i64(f.file_id).i64(99998888).bytes(ref).i32(m.date).str(
                    f.mime_type
                ).i64(len(f.data)).i32(f.dc_id)
                attrs: list[tuple[str, Any]] = [("filename", f.file_name)]
                if is_video:
                    attrs.append(
                        (
                            "video",
                            f.duration if f.duration > 0 else 1.0,
                            f.width or 320,
                            f.height or 240,
                            f.supports_streaming,
                        )
                    )

                def _write_attr(ww: TLWriter, attr: tuple[str, Any]) -> None:
                    if attr[0] == "filename":
                        ww.u32(TL_DOCUMENT_ATTRIBUTE_FILENAME).str(attr[1])
                    else:
                        vflags = (1 << 1) if attr[4] else 0
                        ww.u32(TL_DOCUMENT_ATTRIBUTE_VIDEO).u32(vflags).f64(attr[1]).i32(
                            attr[2]
                        ).i32(attr[3])

                w.vector(attrs, _write_attr)
        if m.grouped_id is not None:
            w.i64(m.grouped_id)

    def _write_message_or_empty(
        self,
        w: TLWriter,
        entry: MockMessage | tuple[int, int | None, int | None],
        layer: int,
    ) -> None:
        if isinstance(entry, MockMessage):
            self._write_message(w, entry, layer)
        else:
            self._write_message_empty(
                w, entry[0], peer_channel_id=entry[1], peer_user_id=entry[2]
            )

    def _write_forum_topic(
        self, w: TLWriter, topic: MockForumTopic, channel_id: int, layer: int
    ) -> None:
        cid = TL_FORUM_TOPIC_L234 if layer >= 233 else TL_FORUM_TOPIC_L222
        flags = 0
        if topic.closed:
            flags |= 1 << 2
        if topic.pinned:
            flags |= 1 << 3
        w.u32(cid).u32(flags).i32(topic.id).i32(topic.date)
        w.u32(TL_PEER_CHANNEL).i64(channel_id)
        w.str(topic.title).i32(topic.icon_color)
        w.i32(topic.top_message).i32(topic.top_message).i32(topic.top_message)
        w.i32(0).i32(0).i32(0)
        if layer >= 233:
            w.i32(0)  # unread_poll_votes_count
        w.u32(TL_PEER_CHANNEL).i64(channel_id)
        w.u32(TL_PEER_NOTIFY_SETTINGS).u32(0)

    def _read_input_peer(self, r: TLReader) -> tuple[str, int]:
        cid = r.u32()
        if cid == TL_INPUT_PEER_EMPTY:
            return "empty", 0
        if cid == TL_INPUT_PEER_SELF:
            return "self", 0
        if cid == TL_INPUT_PEER_CHAT:
            return "chat", r.i64()
        if cid == TL_INPUT_PEER_USER:
            uid = r.i64()
            _ah = r.i64()
            return "user", uid
        if cid == TL_INPUT_PEER_CHANNEL:
            ch_id = r.i64()
            _ah = r.i64()
            return "channel", ch_id
        if cid == TL_INPUT_PEER_USER_FROM_MSG:
            self._read_input_peer(r)
            _mid = r.i32()
            return "user", r.i64()
        if cid == TL_INPUT_PEER_CHANNEL_FROM_MSG:
            self._read_input_peer(r)
            _mid = r.i32()
            return "channel", r.i64()
        raise ValueError(f"Unsupported InputPeer constructor 0x{cid:08x}")

    def _read_input_channel(self, r: TLReader) -> int | None:
        cid = r.u32()
        if cid == TL_INPUT_CHANNEL_EMPTY:
            return None
        if cid == TL_INPUT_CHANNEL:
            ch_id = r.i64()
            _ah = r.i64()
            return ch_id
        if cid == TL_INPUT_CHANNEL_FROM_MSG:
            self._read_input_peer(r)
            _mid = r.i32()
            return r.i64()
        raise ValueError(f"Unsupported InputChannel constructor 0x{cid:08x}")

    def _read_input_message_ids(self, r: TLReader) -> list[tuple[str, int]]:
        def _item(rr: TLReader) -> tuple[str, int]:
            mcid = rr.u32()
            if mcid == TL_INPUT_MESSAGE_ID:
                return "id", rr.i32()
            if mcid == TL_INPUT_MESSAGE_REPLY_TO:
                return "reply_to", rr.i32()
            if mcid == TL_INPUT_MESSAGE_PINNED:
                return "pinned", 0
            if mcid == TL_INPUT_MESSAGE_CALLBACK_QUERY:
                mid = rr.i32()
                _qid = rr.i64()
                return "id", mid
            raise ValueError(f"Unsupported InputMessage constructor 0x{mcid:08x}")

        return r.vector(_item)

    def _read_input_reply_to(self, r: TLReader) -> tuple[int | None, int | None]:
        cid = r.u32()
        if cid in (TL_INPUT_REPLY_TO_MESSAGE_L222, TL_INPUT_REPLY_TO_MESSAGE_L234):
            flags = r.u32()
            reply_to_msg_id = r.i32()
            top_msg_id = r.i32() if (flags & (1 << 0)) else None
            if flags & (1 << 1):
                self._read_input_peer(r)
            if flags & (1 << 2):
                _qt = r.str()
            if flags & (1 << 3):
                raise ValueError("Skipping quote_entities in InputReplyToMessage is not supported")
            if flags & (1 << 4):
                _qo = r.i32()
            if flags & (1 << 5):
                self._read_input_peer(r)
            if flags & (1 << 6):
                _todo = r.i32()
            if flags & (1 << 7):
                _poll = r.bytes()
            return reply_to_msg_id, top_msg_id
        if cid == TL_INPUT_REPLY_TO_STORY:
            self._read_input_peer(r)
            _sid = r.i32()
            return None, None
        if cid == TL_INPUT_REPLY_TO_MONO_FORUM:
            self._read_input_peer(r)
            return None, None
        if cid == TL_INPUT_REPLY_TO_EPHEMERAL:
            _eid = r.i32()
            return None, None
        raise ValueError(f"Unsupported InputReplyTo constructor 0x{cid:08x}")

    def _skip_input_file(self, r: TLReader) -> None:
        cid = r.u32()
        if cid == TL_INPUT_FILE:
            _fid = r.i64()
            _parts = r.i32()
            _name = r.str()
            _md5 = r.str()
        elif cid == TL_INPUT_FILE_BIG:
            _fid = r.i64()
            _parts = r.i32()
            _name = r.str()
        else:
            raise ValueError(f"Unsupported InputFile constructor 0x{cid:08x}")

    def _skip_input_document(self, r: TLReader) -> None:
        cid = r.u32()
        if cid == TL_INPUT_DOCUMENT_EMPTY:
            return
        if cid == TL_INPUT_DOCUMENT:
            _id = r.i64()
            _ah = r.i64()
            _ref = r.bytes()
            return
        raise ValueError(f"Unsupported InputDocument constructor 0x{cid:08x}")

    def _skip_input_photo(self, r: TLReader) -> None:
        cid = r.u32()
        if cid == TL_INPUT_PHOTO_EMPTY:
            return
        if cid == TL_INPUT_PHOTO:
            _id = r.i64()
            _ah = r.i64()
            _ref = r.bytes()
            return
        raise ValueError(f"Unsupported InputPhoto constructor 0x{cid:08x}")

    def _read_message_entity(self, r: TLReader) -> dict[str, Any]:
        cid = r.u32()
        if cid == TL_MESSAGE_ENTITY_BLOCKQUOTE:
            eflags = r.u32()
            offset = r.i32()
            length = r.i32()
            return {
                "kind": "blockquote",
                "offset": offset,
                "length": length,
                "collapsed": bool(eflags & (1 << 0)),
            }
        offset = r.i32()
        length = r.i32()
        simple_kinds = {
            TL_MESSAGE_ENTITY_UNKNOWN: "unknown",
            TL_MESSAGE_ENTITY_MENTION: "mention",
            TL_MESSAGE_ENTITY_HASHTAG: "hashtag",
            TL_MESSAGE_ENTITY_BOT_COMMAND: "bot_command",
            TL_MESSAGE_ENTITY_URL: "url",
            TL_MESSAGE_ENTITY_EMAIL: "email",
            TL_MESSAGE_ENTITY_PHONE: "phone",
            TL_MESSAGE_ENTITY_BOLD: "bold",
            TL_MESSAGE_ENTITY_ITALIC: "italic",
            TL_MESSAGE_ENTITY_CODE: "code",
            TL_MESSAGE_ENTITY_UNDERLINE: "underline",
            TL_MESSAGE_ENTITY_STRIKE: "strike",
            TL_MESSAGE_ENTITY_SPOILER: "spoiler",
        }
        if cid in simple_kinds:
            return {"kind": simple_kinds[cid], "offset": offset, "length": length}
        if cid == TL_MESSAGE_ENTITY_PRE:
            return {
                "kind": "pre",
                "offset": offset,
                "length": length,
                "language": r.str(),
            }
        if cid == TL_MESSAGE_ENTITY_TEXT_URL:
            return {
                "kind": "text_url",
                "offset": offset,
                "length": length,
                "url": r.str(),
            }
        if cid == TL_MESSAGE_ENTITY_MENTION_NAME:
            return {
                "kind": "mention_name",
                "offset": offset,
                "length": length,
                "user_id": r.i64(),
            }
        raise ValueError(f"Unsupported MessageEntity constructor 0x{cid:08x}")

    def _skip_document_attribute(self, r: TLReader) -> None:
        cid = r.u32()
        if cid == TL_DOCUMENT_ATTRIBUTE_FILENAME:
            _fn = r.str()
        elif cid == TL_DOCUMENT_ATTRIBUTE_IMAGE_SIZE:
            _w = r.i32()
            _h = r.i32()
        elif cid in (TL_DOCUMENT_ATTRIBUTE_ANIMATED, TL_DOCUMENT_ATTRIBUTE_HAS_STICKERS):
            return
        elif cid == TL_DOCUMENT_ATTRIBUTE_VIDEO:
            flags = r.u32()
            _dur = r.f64()
            _w = r.i32()
            _h = r.i32()
            if flags & (1 << 2):
                _preload = r.i32()
            if flags & (1 << 4):
                _start_ts = r.f64()
            if flags & (1 << 5):
                _codec = r.str()
        elif cid == TL_DOCUMENT_ATTRIBUTE_AUDIO:
            flags = r.u32()
            _dur = r.i32()
            if flags & (1 << 0):
                _title = r.str()
            if flags & (1 << 1):
                _perf = r.str()
            if flags & (1 << 2):
                _wave = r.bytes()
        else:
            raise ValueError(f"Unsupported DocumentAttribute constructor 0x{cid:08x}")

    def _skip_input_media(self, r: TLReader) -> str:
        cid = r.u32()
        if cid == TL_INPUT_MEDIA_EMPTY:
            return "empty"
        if cid in (TL_INPUT_MEDIA_UPLOADED_PHOTO_L222, TL_INPUT_MEDIA_UPLOADED_PHOTO_L234):
            flags = r.u32()
            self._skip_input_file(r)
            if flags & (1 << 0):
                r.vector(lambda rr: self._skip_input_document(rr))
            if flags & (1 << 1):
                _ttl = r.i32()
            if cid == TL_INPUT_MEDIA_UPLOADED_PHOTO_L234 and (flags & (1 << 3)):
                self._skip_input_document(r)
            return "photo"
        if cid in (TL_INPUT_MEDIA_PHOTO_L222, TL_INPUT_MEDIA_PHOTO_L234):
            flags = r.u32()
            self._skip_input_photo(r)
            if flags & (1 << 0):
                _ttl = r.i32()
            if cid == TL_INPUT_MEDIA_PHOTO_L234 and (flags & (1 << 2)):
                self._skip_input_document(r)
            return "photo"
        if cid == TL_INPUT_MEDIA_UPLOADED_DOCUMENT:
            flags = r.u32()
            self._skip_input_file(r)
            if flags & (1 << 2):
                self._skip_input_file(r)
            _mime = r.str()
            r.vector(lambda rr: self._skip_document_attribute(rr))
            if flags & (1 << 0):
                r.vector(lambda rr: self._skip_input_document(rr))
            if flags & (1 << 6):
                self._skip_input_photo(r)
            if flags & (1 << 7):
                _vts = r.i32()
            if flags & (1 << 1):
                _ttl = r.i32()
            return "document"
        if cid == TL_INPUT_MEDIA_DOCUMENT:
            flags = r.u32()
            self._skip_input_document(r)
            if flags & (1 << 3):
                self._skip_input_photo(r)
            if flags & (1 << 4):
                _vts = r.i32()
            if flags & (1 << 0):
                _ttl = r.i32()
            if flags & (1 << 1):
                _query = r.str()
            return "document"
        return "unknown"

    async def _dispatch_rpc(
        self,
        payload: bytes,
        *,
        session_id: int,
        auth_key_id: int,
        layer: int,
        takeout_id: int | None,
        without_updates: bool,
    ) -> tuple[str, bytes, str | None]:
        r = TLReader(payload)
        cid = r.u32()

        rpc_names = {
            TL_HELP_GET_CONFIG: "help.getConfig",
            TL_HELP_GET_APP_CONFIG: "help.getAppConfig",
            TL_HELP_GET_CDN_CONFIG: "help.getCdnConfig",
            TL_AUTH_SEND_CODE: "auth.sendCode",
            TL_AUTH_SIGN_IN: "auth.signIn",
            TL_ACCOUNT_GET_PASSWORD: "account.getPassword",
            TL_AUTH_CHECK_PASSWORD: "auth.checkPassword",
            TL_AUTH_EXPORT_LOGIN_TOKEN: "auth.exportLoginToken",
            TL_AUTH_IMPORT_LOGIN_TOKEN: "auth.importLoginToken",
            TL_AUTH_LOG_OUT: "auth.logOut",
            TL_AUTH_EXPORT_AUTHORIZATION: "auth.exportAuthorization",
            TL_AUTH_IMPORT_AUTHORIZATION: "auth.importAuthorization",
            TL_MESSAGES_GET_DIALOGS: "messages.getDialogs",
            TL_CHANNELS_GET_CHANNELS: "channels.getChannels",
            TL_CHANNELS_GET_FULL_CHANNEL: "channels.getFullChannel",
            TL_CHANNELS_GET_PARTICIPANTS: "channels.getParticipants",
            TL_MESSAGES_GET_HISTORY: "messages.getHistory",
            TL_CHANNELS_GET_MESSAGES: "channels.getMessages",
            TL_MESSAGES_GET_MESSAGES: "messages.getMessages",
            TL_CONTACTS_RESOLVE_USERNAME: "contacts.resolveUsername",
            TL_USERS_GET_USERS: "users.getUsers",
            TL_CONTACTS_GET_BLOCKED: "contacts.getBlocked",
            TL_MESSAGES_GET_REPLIES: "messages.getReplies",
            TL_MESSAGES_GET_FORUM_TOPICS: "messages.getForumTopics",
            TL_MESSAGES_GET_FORUM_TOPICS_BY_ID: "messages.getForumTopicsByID",
            TL_CHANNELS_GET_FORUM_TOPICS_LEGACY: "channels.getForumTopics",
            TL_UPLOAD_GET_FILE: "upload.getFile",
            TL_UPLOAD_GET_CDN_FILE: "upload.getCdnFile",
            TL_UPLOAD_REUPLOAD_CDN_FILE: "upload.reuploadCdnFile",
            TL_UPLOAD_GET_CDN_FILE_HASHES: "upload.getCdnFileHashes",
            TL_UPLOAD_SAVE_FILE_PART: "upload.saveFilePart",
            TL_UPLOAD_SAVE_BIG_FILE_PART: "upload.saveBigFilePart",
            TL_MESSAGES_SEND_MESSAGE: "messages.sendMessage",
            TL_MESSAGES_SEND_MEDIA: "messages.sendMedia",
            TL_MESSAGES_SEND_MULTI_MEDIA: "messages.sendMultiMedia",
            TL_MESSAGES_FORWARD_MESSAGES: "messages.forwardMessages",
            TL_ACCOUNT_INIT_TAKEOUT_SESSION: "account.initTakeoutSession",
            TL_ACCOUNT_FINISH_TAKEOUT_SESSION: "account.finishTakeoutSession",
        }
        rpc_name = rpc_names.get(cid, f"unknown_0x{cid:08x}")

        self.cluster.audit_log.append(
            AuditEntry(
                dc_id=self.dc_id,
                port=self.port,
                is_media_only=self.is_media_only,
                auth_key_id=auth_key_id,
                session_id=session_id,
                rpc_name=rpc_name,
                takeout_id=takeout_id,
                layer=layer,
                without_updates=without_updates,
            )
        )

        if takeout_id is not None and takeout_id not in self.cluster.active_takeouts:
            return rpc_name, self._rpc_error(400, "TAKEOUT_INVALID"), None

        participant_filter: int | None = None
        if cid == TL_CHANNELS_GET_PARTICIPANTS:
            try:
                peek = TLReader(payload[4:])
                _ = self._read_input_channel(peek)
                participant_filter = peek.u32()
            except ValueError:
                participant_filter = None

        rule = self.cluster.faults.pop_matching(
            rpc_name, self.dc_id, participant_filter=participant_filter
        )
        if rule is not None:
            if rule.on_trigger is not None:
                rule.on_trigger(
                    self.cluster,
                    {
                        "rpc_name": rpc_name,
                        "dc_id": self.dc_id,
                        "session_id": session_id,
                        "auth_key_id": auth_key_id,
                        "takeout_id": takeout_id,
                        "layer": layer,
                    },
                )
            if rule.action == "tcp_reset":
                return rpc_name, b"", "tcp_reset"
            if rule.action == "stall":
                await asyncio.sleep(rule.stall_seconds)
            elif rule.action == "rpc_error":
                if rule.error_message == "FILE_REFERENCE_EXPIRED":
                    for f in self.cluster.files.values():
                        f.ref_expired = True
                return rpc_name, self._rpc_error(rule.error_code, rule.error_message), None
            elif rule.action == "cdn_reupload_needed" and cid == TL_UPLOAD_GET_CDN_FILE:
                return (
                    rpc_name,
                    TLWriter()
                    .u32(TL_UPLOAD_CDN_FILE_REUPLOAD_NEEDED)
                    .bytes(b"req_token_1")
                    .build(),
                    None,
                )

        if cid == TL_HELP_GET_CONFIG:
            dc_opts: list[tuple[int, int, str, int]] = []
            for (d_id, media_only), port in sorted(self.cluster.dc_ports.items()):
                flags = 0
                if media_only:
                    flags |= 1 << 1
                if d_id == 203:
                    flags |= 1 << 3
                dc_opts.append((flags, d_id, "127.0.0.1", port))
            now = int(time.time())
            w = TLWriter().u32(TL_CONFIG).u32(0).i32(now).i32(now + 3600).bool(False).i32(self.dc_id)
            w.vector(
                dc_opts,
                lambda ww, o: ww.u32(TL_DC_OPTION).u32(o[0]).i32(o[1]).str(o[2]).i32(o[3]),
            )
            w.str("mock.telegram.org")
            for val in (200, 200000, 100, 1000, 5000, 10000, 300000, 5000, 2000, 60000, 50, 86400, 86400, 86400, 604800, 200, 3600, 60000, 30000, 10000, 30000):
                w.i32(val)
            w.str("https://t.me/").i32(1024).i32(4096).i32(self.dc_id)
            return rpc_name, w.build(), None

        if cid == TL_HELP_GET_APP_CONFIG:
            req_hash = r.i32()
            if req_hash == 42:
                return rpc_name, TLWriter().u32(TL_HELP_APP_CONFIG_NOT_MODIFIED).build(), None
            items = [
                ("small_queue_max_active_operations_count", 4.0),
                ("large_queue_max_active_operations_count", 2.0),
                ("upload_max_fileparts_default", 4000.0),
                ("upload_max_fileparts_premium", 8000.0),
            ]
            w = TLWriter().u32(TL_HELP_APP_CONFIG).i32(42).u32(TL_JSON_OBJECT)
            w.vector(
                items,
                lambda ww, kv: ww.u32(TL_JSON_OBJECT_VALUE).str(kv[0]).u32(TL_JSON_NUMBER).f64(kv[1]),
            )
            return rpc_name, w.build(), None

        if cid == TL_HELP_GET_CDN_CONFIG:
            w = TLWriter().u32(TL_CDN_CONFIG).vector(
                [(203, self.cluster.cdn_rsa.public_pem)],
                lambda ww, item: ww.u32(TL_CDN_PUBLIC_KEY).i32(item[0]).str(item[1]),
            )
            return rpc_name, w.build(), None

        if cid == TL_AUTH_SEND_CODE:
            _phone = r.str()
            return (
                rpc_name,
                TLWriter()
                .u32(TL_AUTH_SENT_CODE)
                .u32(0)
                .u32(TL_AUTH_SENT_CODE_TYPE_SMS)
                .i32(5)
                .str("mock_code_hash")
                .build(),
                None,
            )

        if cid == TL_AUTH_SIGN_IN:
            flags = r.u32()
            _phone = r.str()
            _code_hash = r.str()
            code = r.str() if (flags & 1) else ""
            if code != self.cluster.expected_phone_code:
                return rpc_name, self._rpc_error(400, "PHONE_CODE_INVALID"), None
            if self.cluster.require_2fa:
                return rpc_name, self._rpc_error(401, "SESSION_PASSWORD_NEEDED"), None
            self.cluster.authorized_keys.add(auth_key_id)
            w = TLWriter().u32(TL_AUTH_AUTHORIZATION).u32(0)
            self._write_user(w, self.cluster.current_user(auth_key_id), layer)
            return rpc_name, w.build(), None

        if cid == TL_ACCOUNT_GET_PASSWORD:
            p_bytes = DH_PRIME_BYTES
            srp_b = pow(DH_G, 1234567, DH_PRIME).to_bytes(256, "big")
            w = TLWriter().u32(TL_ACCOUNT_PASSWORD).u32((1 << 2) | (1 << 3))
            w.u32(TL_PASSWORD_KDF_ALGO_MODPOW).bytes(self.cluster.srp_salt1).bytes(self.cluster.srp_salt2).i32(DH_G).bytes(p_bytes)
            w.bytes(srp_b).i64(987654321).str("mock-hint")
            w.u32(TL_PASSWORD_KDF_ALGO_MODPOW).bytes(self.cluster.srp_salt1).bytes(self.cluster.srp_salt2).i32(DH_G).bytes(p_bytes)
            w.u32(TL_SECURE_PASSWORD_KDF_ALGO_UNKNOWN).bytes(secrets.token_bytes(32))
            return rpc_name, w.build(), None

        if cid == TL_AUTH_CHECK_PASSWORD:
            pcid = r.u32()
            if pcid != TL_INPUT_CHECK_PASSWORD_SRP:
                return rpc_name, self._rpc_error(400, "PASSWORD_HASH_INVALID"), None
            _srp_id = r.i64()
            a_bytes = r.bytes()
            m1_bytes = r.bytes()
            if not a_bytes or not m1_bytes:
                return rpc_name, self._rpc_error(400, "PASSWORD_HASH_INVALID"), None
            self.cluster.authorized_keys.add(auth_key_id)
            w = TLWriter().u32(TL_AUTH_AUTHORIZATION).u32(0)
            self._write_user(w, self.cluster.current_user(auth_key_id), layer)
            return rpc_name, w.build(), None

        if cid == TL_AUTH_EXPORT_LOGIN_TOKEN:
            self.cluster._qr_poll_count += 1
            if self.cluster._qr_poll_count <= self.cluster.qr_polls_before_success:
                return (
                    rpc_name,
                    TLWriter()
                    .u32(TL_AUTH_LOGIN_TOKEN)
                    .i32(int(time.time()) + 30)
                    .bytes(b"qr_login_token_bytes")
                    .build(),
                    None,
                )
            if self.cluster.qr_migrate_dc is not None and self.cluster.qr_migrate_dc != self.dc_id:
                return (
                    rpc_name,
                    TLWriter()
                    .u32(TL_AUTH_LOGIN_TOKEN_MIGRATE_TO)
                    .i32(self.cluster.qr_migrate_dc)
                    .bytes(b"qr_migrate_tok")
                    .build(),
                    None,
                )
            if self.cluster.require_2fa and auth_key_id not in self.cluster.authorized_keys:
                return rpc_name, self._rpc_error(401, "SESSION_PASSWORD_NEEDED"), None
            self.cluster.authorized_keys.add(auth_key_id)
            w = TLWriter().u32(TL_AUTH_LOGIN_TOKEN_SUCCESS).u32(TL_AUTH_AUTHORIZATION).u32(0)
            self._write_user(w, self.cluster.current_user(auth_key_id), layer)
            return rpc_name, w.build(), None

        if cid == TL_AUTH_IMPORT_LOGIN_TOKEN:
            if self.cluster.require_2fa and auth_key_id not in self.cluster.authorized_keys:
                return rpc_name, self._rpc_error(401, "SESSION_PASSWORD_NEEDED"), None
            self.cluster.authorized_keys.add(auth_key_id)
            w = TLWriter().u32(TL_AUTH_LOGIN_TOKEN_SUCCESS).u32(TL_AUTH_AUTHORIZATION).u32(0)
            self._write_user(w, self.cluster.current_user(auth_key_id), layer)
            return rpc_name, w.build(), None

        if cid == TL_AUTH_LOG_OUT:
            self.cluster.authorized_keys.discard(auth_key_id)
            return rpc_name, TLWriter().u32(TL_AUTH_LOGGED_OUT).u32(0).build(), None

        if cid == TL_AUTH_EXPORT_AUTHORIZATION:
            target_dc = r.i32()
            tok = secrets.token_bytes(16)
            cur_user = self.cluster.current_user(auth_key_id)
            self.cluster.exported_auths[cur_user.id] = (target_dc, tok)
            self.cluster.exported_auths_by_dc[(cur_user.id, target_dc)] = tok
            return (
                rpc_name,
                TLWriter()
                .u32(TL_AUTH_EXPORTED_AUTHORIZATION)
                .i64(cur_user.id)
                .bytes(tok)
                .build(),
                None,
            )

        if cid == TL_AUTH_IMPORT_AUTHORIZATION:
            uid = r.i64()
            auth_bytes = r.bytes()
            expected = self.cluster.exported_auths_by_dc.get((uid, self.dc_id))
            if expected is not None:
                if not secrets.compare_digest(auth_bytes, expected):
                    return rpc_name, self._rpc_error(400, "AUTH_BYTES_INVALID"), None
            elif any(u == uid for u, _dc in self.cluster.exported_auths_by_dc):
                return rpc_name, self._rpc_error(400, "AUTH_BYTES_INVALID"), None
            self.cluster.authorized_keys.add(auth_key_id)
            u = self.cluster.users.get(uid, self.cluster.current_user(auth_key_id))
            w = TLWriter().u32(TL_AUTH_AUTHORIZATION).u32(0)
            self._write_user(w, u, layer)
            return rpc_name, w.build(), None

        if cid == TL_MESSAGES_GET_DIALOGS:
            ch_list = list(self.cluster.channels.values())
            msgs = [m for ch in ch_list for m in self.cluster.messages.get(ch.id, [])]
            w = TLWriter()
            if layer >= 234:
                w.u32(TL_MESSAGES_DIALOGS_L234).u32(0)  # flags (no topics)
            else:
                w.u32(TL_MESSAGES_DIALOGS_L222)

            def _write_dialog(ww: TLWriter, ch: MockChannel) -> None:
                dcid = TL_DIALOG_L234 if layer >= 233 else TL_DIALOG_L222
                ww.u32(dcid).u32(0).u32(TL_PEER_CHANNEL).i64(ch.id)
                top = max((m.id for m in self.cluster.messages.get(ch.id, [])), default=1)
                ww.i32(top).i32(top).i32(top).i32(0).i32(0).i32(0)
                if layer >= 233:
                    ww.i32(0)  # unread_poll_votes_count
                ww.u32(TL_PEER_NOTIFY_SETTINGS).u32(0)

            w.vector(ch_list, _write_dialog)
            w.vector(msgs, lambda ww, mm: self._write_message(ww, mm, layer))
            w.vector(ch_list, lambda ww, ch: self._write_channel(ww, ch, layer))
            w.vector([self.cluster.self_user], lambda ww, uu: self._write_user(ww, uu, layer))
            return rpc_name, w.build(), None

        if cid == TL_CHANNELS_GET_CHANNELS:
            ch_list = list(self.cluster.channels.values())
            w = TLWriter().u32(TL_MESSAGES_CHATS).vector(
                ch_list, lambda ww, ch: self._write_channel(ww, ch, layer)
            )
            return rpc_name, w.build(), None

        if cid == TL_CHANNELS_GET_FULL_CHANNEL:
            ch_id = self._read_input_channel(r)
            if ch_id is None or ch_id not in self.cluster.channels:
                return rpc_name, self._rpc_error(400, "CHANNEL_INVALID"), None
            ch = self.cluster.channels[ch_id]
            cf_cid = TL_CHANNEL_FULL_L234 if layer >= 233 else TL_CHANNEL_FULL_L222
            cf_flags = 1 << 3  # can_view_participants
            if ch.linked_chat_id is not None:
                cf_flags |= 1 << 14
            top_id = max((m.id for m in self.cluster.messages.get(ch.id, [])), default=0)
            w = TLWriter().u32(TL_MESSAGES_CHAT_FULL)
            w.u32(cf_cid).u32(cf_flags).u32(0)
            w.i64(ch.id).str("")
            w.i32(top_id).i32(top_id).i32(0)
            w.u32(TL_PHOTO_EMPTY).i64(0)
            w.u32(TL_PEER_NOTIFY_SETTINGS).u32(0)
            w.vector([], lambda ww, _b: None)
            if ch.linked_chat_id is not None:
                w.i64(ch.linked_chat_id)
            w.i32(1)  # pts
            chats = [ch]
            if ch.linked_chat_id is not None and ch.linked_chat_id in self.cluster.channels:
                chats.append(self.cluster.channels[ch.linked_chat_id])
            w.vector(chats, lambda ww, c: self._write_channel(ww, c, layer))
            w.vector([], lambda ww, _u: None)
            return rpc_name, w.build(), None

        if cid in (
            TL_MESSAGES_GET_FORUM_TOPICS,
            TL_MESSAGES_GET_FORUM_TOPICS_BY_ID,
            TL_CHANNELS_GET_FORUM_TOPICS_LEGACY,
        ):
            if cid == TL_MESSAGES_GET_FORUM_TOPICS_BY_ID:
                peer_kind, peer_id = self._read_input_peer(r)
                topic_ids = set(r.vector(lambda rr: rr.i32()))
                q = ""
                offset_topic = 0
                limit = 100
            else:
                tflags = r.u32()
                peer_kind, peer_id = self._read_input_peer(r)
                q = r.str() if (tflags & 1) else ""
                _offset_date = r.i32()
                _offset_id = r.i32()
                offset_topic = r.i32()
                limit = r.i32()
                topic_ids = None

            ch = self.cluster.channels.get(peer_id) if peer_kind == "channel" else None
            if ch is None:
                return rpc_name, self._rpc_error(400, "CHANNEL_INVALID"), None

            topics = sorted(ch.topics, key=lambda t: t.id, reverse=True)
            if topic_ids is not None:
                topics = [t for t in topics if t.id in topic_ids]
            if q:
                ql = q.lower()
                topics = [t for t in topics if ql in t.title.lower()]
            total = len(topics)
            if offset_topic > 0:
                topics = [t for t in topics if t.id < offset_topic]
            eff_limit = limit if limit > 0 else 100
            page = topics[:eff_limit]

            w = TLWriter().u32(TL_MESSAGES_FORUM_TOPICS).u32(0).i32(total)
            w.vector(page, lambda ww, tp: self._write_forum_topic(ww, tp, ch.id, layer))
            w.vector([], lambda ww, _m: None)
            w.vector([ch], lambda ww, c: self._write_channel(ww, c, layer))
            w.vector([], lambda ww, _u: None)
            w.i32(1)  # pts
            return rpc_name, w.build(), None

        if cid == TL_CHANNELS_GET_PARTICIPANTS:
            ch_id = self._read_input_channel(r)
            flt_cid = r.u32()
            query = ""
            if flt_cid in (
                TL_CHANNEL_PARTICIPANTS_KICKED,
                TL_CHANNEL_PARTICIPANTS_BANNED,
                TL_CHANNEL_PARTICIPANTS_SEARCH,
                TL_CHANNEL_PARTICIPANTS_CONTACTS,
            ):
                query = r.str()
            elif flt_cid == TL_CHANNEL_PARTICIPANTS_MENTIONS:
                mflags = r.u32()
                if mflags & 1:
                    query = r.str()
                if mflags & 2:
                    _top_msg_id = r.i32()
            offset = r.i32()
            limit = r.i32()
            _hash = r.i64()

            if ch_id is None or ch_id not in self.cluster.channels:
                return rpc_name, self._rpc_error(400, "CHANNEL_INVALID"), None
            ch = self.cluster.channels[ch_id]

            if flt_cid == TL_CHANNEL_PARTICIPANTS_ADMINS:
                pool = list(ch.admins) if ch.admins is not None else []
            elif flt_cid == TL_CHANNEL_PARTICIPANTS_KICKED:
                pool = list(ch.kicked) if ch.kicked is not None else []
            elif flt_cid == TL_CHANNEL_PARTICIPANTS_BANNED:
                pool = list(ch.banned) if ch.banned is not None else []
            elif flt_cid == TL_CHANNEL_PARTICIPANTS_BOTS:
                pool = (
                    list(ch.bots)
                    if ch.bots is not None
                    else [u for u in ch.participants if u.is_bot]
                )
            else:
                pool = list(ch.participants)

            if query:
                ql = query.lower()
                pool = [
                    u
                    for u in pool
                    if ql in u.username.lower()
                    or ql in u.first_name.lower()
                    or ql in u.last_name.lower()
                ]

            total = len(pool)
            start = max(0, offset)
            eff_limit = limit if limit > 0 else 100
            page = pool[start : start + eff_limit]

            cp_cid = TL_CHANNEL_PARTICIPANT_L233 if layer >= 233 else TL_CHANNEL_PARTICIPANT
            w = TLWriter().u32(TL_CHANNELS_CHANNEL_PARTICIPANTS).i32(total)
            w.vector(
                page,
                lambda ww, u: ww.u32(cp_cid).u32(0).i64(u.id).i32(1700000000),
            )
            w.vector([ch], lambda ww, c: self._write_channel(ww, c, layer))
            w.vector(page, lambda ww, u: self._write_user(ww, u, layer))
            return rpc_name, w.build(), None

        if cid in (TL_MESSAGES_GET_HISTORY, TL_CHANNELS_GET_MESSAGES, TL_MESSAGES_GET_MESSAGES, TL_MESSAGES_GET_REPLIES):
            # When messages are queried (e.g., to refresh file_reference), return fresh ref!
            for f in self.cluster.files.values():
                if f.ref_expired:
                    f.file_reference = f.refreshed_reference
                    f.ref_expired = False

            cur_user = self.cluster.current_user(auth_key_id)

            if cid in (TL_MESSAGES_GET_HISTORY, TL_MESSAGES_GET_REPLIES):
                peer_kind, peer_id = self._read_input_peer(r)
                reply_msg_id = r.i32() if cid == TL_MESSAGES_GET_REPLIES else None
                offset_id = r.i32()
                offset_date = r.i32()
                add_offset = r.i32()
                limit = r.i32()
                max_id = r.i32()
                min_id = r.i32()
                _hash = r.i64()

                if peer_kind == "self":
                    target_id = cur_user.id
                else:
                    target_id = peer_id

                pool = list(self.cluster.messages.get(target_id, []))
                if reply_msg_id is not None:
                    pool = [
                        m
                        for m in pool
                        if m.reply_to_msg_id == reply_msg_id
                        or m.reply_to_top_id == reply_msg_id
                    ]
                pool.sort(key=lambda m: m.id, reverse=True)
                if offset_id > 0:
                    pool = [m for m in pool if m.id < offset_id]
                elif offset_date > 0:
                    pool = [m for m in pool if m.date < offset_date]
                if max_id > 0:
                    pool = [m for m in pool if m.id < max_id]
                if min_id > 0:
                    pool = [m for m in pool if m.id > min_id]

                total = len(pool)
                start = max(0, add_offset)
                eff_limit = limit if limit > 0 else 100
                page = pool[start : start + eff_limit]

                ch = self.cluster.channels.get(target_id) if peer_kind == "channel" else None
                if ch is not None:
                    w = TLWriter().u32(TL_MESSAGES_CHANNEL_MESSAGES).u32(0).i32(1).i32(total)
                    w.vector(page, lambda ww, mm: self._write_message(ww, mm, layer))
                    w.vector([], lambda ww, _t: None)
                    w.vector([ch], lambda ww, c: self._write_channel(ww, c, layer))
                    w.vector([cur_user], lambda ww, u: self._write_user(ww, u, layer))
                    return rpc_name, w.build(), None

                w = TLWriter().u32(TL_MESSAGES_MESSAGES)
                w.vector(page, lambda ww, mm: self._write_message(ww, mm, layer))
                w.vector([], lambda ww, _t: None)
                w.vector([], lambda ww, _c: None)
                w.vector([cur_user], lambda ww, u: self._write_user(ww, u, layer))
                return rpc_name, w.build(), None

            if cid == TL_CHANNELS_GET_MESSAGES:
                ch_id = self._read_input_channel(r)
                id_reqs = self._read_input_message_ids(r)
                if ch_id is None or ch_id not in self.cluster.channels:
                    return rpc_name, self._rpc_error(400, "CHANNEL_INVALID"), None
                ch = self.cluster.channels[ch_id]
                ch_msgs = self.cluster.messages.get(ch_id, [])
                by_id = {m.id: m for m in ch_msgs}
                by_reply = {
                    m.reply_to_msg_id: m for m in ch_msgs if m.reply_to_msg_id is not None
                }
                entries: list[MockMessage | tuple[int, int | None, int | None]] = []
                for req_kind, req_mid in id_reqs:
                    found = (
                        by_reply.get(req_mid) or by_id.get(req_mid)
                        if req_kind == "reply_to"
                        else by_id.get(req_mid)
                    )
                    if found is not None:
                        entries.append(found)
                    else:
                        entries.append((req_mid, ch_id, None))
                w = TLWriter().u32(TL_MESSAGES_CHANNEL_MESSAGES).u32(0).i32(1).i32(len(entries))
                w.vector(entries, lambda ww, mm: self._write_message_or_empty(ww, mm, layer))
                w.vector([], lambda ww, _t: None)
                w.vector([ch], lambda ww, c: self._write_channel(ww, c, layer))
                w.vector([cur_user], lambda ww, u: self._write_user(ww, u, layer))
                return rpc_name, w.build(), None

            # TL_MESSAGES_GET_MESSAGES searches across all peers/channels
            id_reqs = self._read_input_message_ids(r)
            all_msgs = [m for msg_list in self.cluster.messages.values() for m in msg_list]
            by_id = {m.id: m for m in all_msgs}
            by_reply = {
                m.reply_to_msg_id: m for m in all_msgs if m.reply_to_msg_id is not None
            }
            entries = []
            for req_kind, req_mid in id_reqs:
                found = (
                    by_reply.get(req_mid) or by_id.get(req_mid)
                    if req_kind == "reply_to"
                    else by_id.get(req_mid)
                )
                if found is not None:
                    entries.append(found)
                else:
                    entries.append((req_mid, None, None))
            ch_list = list(self.cluster.channels.values())
            w = TLWriter().u32(TL_MESSAGES_MESSAGES)
            w.vector(entries, lambda ww, mm: self._write_message_or_empty(ww, mm, layer))
            w.vector([], lambda ww, _t: None)  # topics
            w.vector(ch_list, lambda ww, c: self._write_channel(ww, c, layer))
            w.vector([cur_user], lambda ww, u: self._write_user(ww, u, layer))
            return rpc_name, w.build(), None

        if cid == TL_CONTACTS_RESOLVE_USERNAME:
            _flags = r.u32()
            uname = r.str().lstrip("@")
            ch = next((c for c in self.cluster.channels.values() if c.username == uname), None)
            if ch is None:
                return rpc_name, self._rpc_error(400, "USERNAME_NOT_OCCUPIED"), None
            w = TLWriter().u32(TL_CONTACTS_RESOLVED_PEER).u32(TL_PEER_CHANNEL).i64(ch.id)
            w.vector([ch], lambda ww, c: self._write_channel(ww, c, layer))
            w.vector([], lambda ww, _u: None)
            return rpc_name, w.build(), None

        if cid == TL_CONTACTS_GET_BLOCKED:
            _flags = r.u32()
            offset = r.i32()
            limit = r.i32()
            all_blocked = self.cluster.blocked_peers
            start = max(0, offset)
            lim = max(0, limit)
            sliced = all_blocked[start : start + lim]

            def _write_peer_blocked(ww: TLWriter, item: tuple[str, int]) -> None:
                pkind, pid = item
                pcid = (
                    TL_PEER_CHANNEL
                    if pkind == "channel"
                    else (TL_PEER_CHAT if pkind == "chat" else TL_PEER_USER)
                )
                ww.u32(TL_PEER_BLOCKED).u32(pcid).i64(pid).i32(1700000000)

            if len(all_blocked) > lim or start > 0:
                w = TLWriter().u32(TL_CONTACTS_BLOCKED_SLICE).i32(len(all_blocked))
            else:
                w = TLWriter().u32(TL_CONTACTS_BLOCKED)
            w.vector(sliced, _write_peer_blocked)
            w.vector([], lambda ww, _c: None)
            w.vector([], lambda ww, _u: None)
            return rpc_name, w.build(), None

        if cid == TL_USERS_GET_USERS:
            def _read_input_user(rr: TLReader) -> tuple[str, int]:
                ucid = rr.u32()
                if ucid == TL_INPUT_USER_EMPTY:
                    return "empty", 0
                if ucid == TL_INPUT_USER_SELF:
                    return "self", 0
                if ucid == TL_INPUT_USER:
                    uid = rr.i64()
                    _ah = rr.i64()
                    return "user", uid
                if ucid == TL_INPUT_USER_FROM_MESSAGE:
                    self._read_input_peer(rr)
                    _mid = rr.i32()
                    uid = rr.i64()
                    return "user", uid
                raise ValueError(f"Unsupported InputUser constructor 0x{ucid:08x}")

            req_users = r.vector(_read_input_user)
            cur_user = self.cluster.current_user(auth_key_id)
            matched_users: list[MockUser] = []
            for kind, uid in req_users:
                if kind == "empty":
                    continue
                if kind == "self":
                    matched_users.append(cur_user)
                elif kind == "user":
                    if uid == cur_user.id:
                        matched_users.append(cur_user)
                    elif uid in self.cluster.users:
                        matched_users.append(self.cluster.users[uid])
            w = TLWriter().vector(matched_users, lambda ww, u: self._write_user(ww, u, layer))
            return rpc_name, w.build(), None

        if cid == TL_UPLOAD_GET_FILE:
            flags = r.u32()
            precise = (flags & 1) != 0
            cdn_supported = (flags & 2) != 0
            loc_cid = r.u32()
            file_id = 0
            file_ref = b""
            if loc_cid == TL_INPUT_DOCUMENT_FILE_LOCATION or loc_cid == TL_INPUT_PHOTO_FILE_LOCATION:
                file_id = r.i64()
                _ah = r.i64()
                file_ref = r.bytes()
                _thumb = r.str()
            elif loc_cid == TL_INPUT_FILE_LOCATION:
                _vol = r.i64()
                file_id = r.i32()
                _sec = r.i64()
                file_ref = r.bytes()
            else:
                return rpc_name, self._rpc_error(400, "LOCATION_INVALID"), None
            offset = r.i64()
            limit = r.i32()

            # Strict Telegram alignment & single-1MiB-boundary validation
            one_mib = 1_048_576
            if offset < 0:
                return rpc_name, self._rpc_error(400, "OFFSET_INVALID"), None
            if limit <= 0 or limit > one_mib:
                return rpc_name, self._rpc_error(400, "LIMIT_INVALID"), None
            if not precise:
                if offset % 4096 != 0:
                    return rpc_name, self._rpc_error(400, "OFFSET_INVALID"), None
                if one_mib % limit != 0:
                    return rpc_name, self._rpc_error(400, "LIMIT_INVALID"), None
            else:
                if offset % 1024 != 0:
                    return rpc_name, self._rpc_error(400, "OFFSET_INVALID"), None
                if limit % 1024 != 0:
                    return rpc_name, self._rpc_error(400, "LIMIT_INVALID"), None
            if (offset // one_mib) != ((offset + limit - 1) // one_mib):
                return rpc_name, self._rpc_error(400, "OFFSET_INVALID"), None

            f = self.cluster.files.get(file_id)
            if f is None:
                return rpc_name, self._rpc_error(400, "FILE_ID_INVALID"), None
            if f.dc_id != self.dc_id:
                return rpc_name, self._rpc_error(303, f"FILE_MIGRATE_{f.dc_id}"), None
            if f.ref_expired or (file_ref and file_ref != f.file_reference):
                return rpc_name, self._rpc_error(400, "FILE_REFERENCE_EXPIRED"), None

            if cdn_supported and f.cdn_enabled:
                hashes = self._build_file_hashes(f, offset)
                w = (
                    TLWriter()
                    .u32(TL_UPLOAD_FILE_CDN_REDIRECT)
                    .i32(f.cdn_dc_id)
                    .bytes(f.cdn_file_token)
                    .bytes(f.cdn_key)
                    .bytes(f.cdn_iv)
                    .vector(hashes, lambda ww, h: ww.u32(TL_FILE_HASH).i64(h[0]).i32(h[1]).bytes(h[2]))
                )
                return rpc_name, w.build(), None

            chunk = f.data[offset : offset + limit]
            w = (
                TLWriter()
                .u32(TL_UPLOAD_FILE)
                .u32(TL_STORAGE_FILE_PARTIAL)
                .i32(1700000100)
                .bytes(chunk)
            )
            return rpc_name, w.build(), None

        if cid == TL_UPLOAD_GET_CDN_FILE:
            token = r.bytes()
            offset = r.i64()
            limit = r.i32()
            f = self.cluster.cdn_tokens.get(token)
            if f is None:
                return rpc_name, self._rpc_error(400, "FILE_TOKEN_INVALID"), None
            if offset < 0 or offset % 4096 != 0:
                return rpc_name, self._rpc_error(400, "OFFSET_INVALID"), None
            if limit <= 0 or limit > 1_048_576 or (1_048_576 % limit != 0):
                return rpc_name, self._rpc_error(400, "LIMIT_INVALID"), None
            if (offset // 1_048_576) != ((offset + limit - 1) // 1_048_576):
                return rpc_name, self._rpc_error(400, "OFFSET_INVALID"), None
            plain = f.data[offset : offset + limit]
            enc = aes_ctr_encrypt(plain, f.cdn_key, f.cdn_iv, offset=offset)
            return rpc_name, TLWriter().u32(TL_UPLOAD_CDN_FILE).bytes(enc).build(), None

        if cid in (TL_UPLOAD_REUPLOAD_CDN_FILE, TL_UPLOAD_GET_CDN_FILE_HASHES):
            token = r.bytes()
            if cid == TL_UPLOAD_REUPLOAD_CDN_FILE:
                _req_tok = r.bytes()
                offset = 0
            else:
                offset = r.i64()
            f = self.cluster.cdn_tokens.get(token)
            if f is None:
                return rpc_name, self._rpc_error(400, "FILE_TOKEN_INVALID"), None
            hashes = self._build_file_hashes(f, offset)
            w = TLWriter().vector(
                hashes, lambda ww, h: ww.u32(TL_FILE_HASH).i64(h[0]).i32(h[1]).bytes(h[2])
            )
            return rpc_name, w.build(), None

        if cid == TL_UPLOAD_SAVE_FILE_PART:
            file_id = r.i64()
            part = r.i32()
            data = r.bytes()
            if part < 0 or len(data) > 524_288:
                return rpc_name, self._rpc_error(400, "FILE_PART_TOO_BIG"), None
            self.cluster.uploaded_parts.setdefault(file_id, {})[part] = data
            return rpc_name, TLWriter().bool(True).build(), None

        if cid == TL_UPLOAD_SAVE_BIG_FILE_PART:
            file_id = r.i64()
            part = r.i32()
            total = r.i32()
            data = r.bytes()
            if total <= 0 or part < 0 or part >= total:
                return rpc_name, self._rpc_error(400, "FILE_PARTS_INVALID"), None
            if len(data) > 524_288:
                return rpc_name, self._rpc_error(400, "FILE_PART_TOO_BIG"), None
            self.cluster.uploaded_parts.setdefault(file_id, {})[part] = data
            return rpc_name, TLWriter().bool(True).build(), None

        if cid in (
            TL_MESSAGES_SEND_MESSAGE,
            TL_MESSAGES_SEND_MEDIA,
            TL_MESSAGES_SEND_MULTI_MEDIA,
            TL_MESSAGES_FORWARD_MESSAGES,
        ):
            if cid == TL_MESSAGES_FORWARD_MESSAGES:
                fflags = r.u32()
                silent = bool(fflags & (1 << 5))
                drop_author = bool(fflags & (1 << 11))
                drop_media_captions = bool(fflags & (1 << 12))
                from_kind, from_id = self._read_input_peer(r)
                src_ids = r.vector(lambda rr: rr.i32())
                _rand_ids = r.vector(lambda rr: rr.i64())
                to_kind, to_id = self._read_input_peer(r)
                top_msg_id = r.i32() if (fflags & (1 << 9)) else None
                reply_to_msg_id: int | None = None
                reply_to_top_id: int | None = top_msg_id
                if fflags & (1 << 22):
                    rt_msg, rt_top = self._read_input_reply_to(r)
                    reply_to_msg_id = rt_msg
                    if rt_top is not None:
                        reply_to_top_id = rt_top

                src_ch = self.cluster.channels.get(from_id) if from_kind == "channel" else None
                if src_ch is not None and src_ch.noforwards:
                    return rpc_name, self._rpc_error(400, "CHAT_FORWARDS_RESTRICTED"), None
                src_id_set = set(src_ids)
                for m in self.cluster.messages.get(from_id, []):
                    if m.id in src_id_set and m.noforwards:
                        return rpc_name, self._rpc_error(400, "CHAT_FORWARDS_RESTRICTED"), None

                count = max(1, len(src_ids))
                new_ids = []
                for _ in range(count):
                    new_ids.append(self.cluster._next_msg_id)
                    self.cluster._next_msg_id += 1
                self.cluster.forwarded_messages.append(
                    {
                        "msg_id": new_ids[0],
                        "msg_ids": new_ids,
                        "from_peer_kind": from_kind,
                        "from_peer_id": from_id,
                        "source_msg_ids": src_ids,
                        "peer_kind": to_kind,
                        "peer_id": to_id,
                        "to_peer_kind": to_kind,
                        "to_peer_id": to_id,
                        "reply_to_msg_id": reply_to_msg_id,
                        "reply_to_top_id": reply_to_top_id,
                        "silent": silent,
                        "drop_author": drop_author,
                        "drop_media_captions": drop_media_captions,
                        "raw_len": len(payload),
                    }
                )
            elif cid == TL_MESSAGES_SEND_MESSAGE:
                sflags = r.u32()
                silent = bool(sflags & (1 << 5))
                peer_kind, peer_id = self._read_input_peer(r)
                reply_to_msg_id, reply_to_top_id = (
                    self._read_input_reply_to(r) if (sflags & (1 << 0)) else (None, None)
                )
                msg_text = r.str()
                _random_id = r.i64()
                entities: list[dict[str, Any]] = []
                if sflags & (1 << 3):
                    if sflags & (1 << 2):
                        raise ValueError("Skipping ReplyMarkup before MessageEntity vector is not supported")
                    entities = r.vector(self._read_message_entity)
                new_id = self.cluster._next_msg_id
                self.cluster._next_msg_id += 1
                new_ids = [new_id]
                self.cluster.sent_media.append(
                    {
                        "msg_id": new_id,
                        "rpc": rpc_name,
                        "peer_kind": peer_kind,
                        "peer_id": peer_id,
                        "reply_to_msg_id": reply_to_msg_id,
                        "reply_to_top_id": reply_to_top_id,
                        "silent": silent,
                        "caption": msg_text,
                        "entities": entities,
                        "media_kind": "text",
                        "raw_len": len(payload),
                    }
                )
            elif cid == TL_MESSAGES_SEND_MEDIA:
                sflags = r.u32()
                silent = bool(sflags & (1 << 5))
                peer_kind, peer_id = self._read_input_peer(r)
                reply_to_msg_id, reply_to_top_id = (
                    self._read_input_reply_to(r) if (sflags & (1 << 0)) else (None, None)
                )
                media_kind = self._skip_input_media(r)
                caption = r.str()
                _random_id = r.i64()
                entities = []
                if sflags & (1 << 3):
                    if sflags & (1 << 2):
                        raise ValueError("Skipping ReplyMarkup before MessageEntity vector is not supported")
                    entities = r.vector(self._read_message_entity)
                new_id = self.cluster._next_msg_id
                self.cluster._next_msg_id += 1
                new_ids = [new_id]
                self.cluster.sent_media.append(
                    {
                        "msg_id": new_id,
                        "rpc": rpc_name,
                        "peer_kind": peer_kind,
                        "peer_id": peer_id,
                        "reply_to_msg_id": reply_to_msg_id,
                        "reply_to_top_id": reply_to_top_id,
                        "silent": silent,
                        "caption": caption,
                        "entities": entities,
                        "media_kind": media_kind,
                        "raw_len": len(payload),
                    }
                )
            else:
                sflags = r.u32()
                silent = bool(sflags & (1 << 5))
                peer_kind, peer_id = self._read_input_peer(r)
                reply_to_msg_id, reply_to_top_id = (
                    self._read_input_reply_to(r) if (sflags & (1 << 0)) else (None, None)
                )
                captions: list[str] = []
                media_kinds: list[str] = []
                entities_list: list[list[dict[str, Any]]] = []

                def _read_single_media(rr: TLReader) -> tuple[str, str, list[dict[str, Any]]]:
                    ism_cid = rr.u32()
                    if ism_cid != TL_INPUT_SINGLE_MEDIA:
                        raise ValueError(f"Unsupported InputSingleMedia constructor 0x{ism_cid:08x}")
                    ism_flags = rr.u32()
                    mk = self._skip_input_media(rr)
                    _rid = rr.i64()
                    cap = rr.str()
                    ents = rr.vector(self._read_message_entity) if (ism_flags & (1 << 0)) else []
                    return mk, cap, ents

                items = r.vector(_read_single_media)
                for mk, cap, ents in items:
                    media_kinds.append(mk)
                    captions.append(cap)
                    entities_list.append(ents)
                count = max(1, len(items))
                new_ids = []
                for _ in range(count):
                    new_ids.append(self.cluster._next_msg_id)
                    self.cluster._next_msg_id += 1
                self.cluster.sent_media.append(
                    {
                        "msg_id": new_ids[0],
                        "msg_ids": new_ids,
                        "rpc": rpc_name,
                        "peer_kind": peer_kind,
                        "peer_id": peer_id,
                        "reply_to_msg_id": reply_to_msg_id,
                        "reply_to_top_id": reply_to_top_id,
                        "silent": silent,
                        "caption": captions[0] if captions else "",
                        "captions": captions,
                        "entities": entities_list,
                        "media_kinds": media_kinds,
                        "raw_len": len(payload),
                    }
                )

            w = TLWriter().u32(TL_UPDATES)
            w.vector(
                new_ids,
                lambda ww, mid: ww.u32(TL_UPDATE_MESSAGE_ID).i32(mid).i64(secrets.randbits(63)),
            )
            w.vector([], lambda ww, _u: None)
            w.vector([], lambda ww, _c: None)
            w.i32(int(time.time())).i32(1)
            return rpc_name, w.build(), None

        if cid == TL_ACCOUNT_INIT_TAKEOUT_SESSION:
            tid = self.cluster._next_takeout_id
            self.cluster._next_takeout_id += 1
            self.cluster.active_takeouts.add(tid)
            self.cluster.active_takeout_owners[tid] = auth_key_id
            return rpc_name, TLWriter().u32(TL_ACCOUNT_TAKEOUT).i64(tid).build(), None

        if cid == TL_ACCOUNT_FINISH_TAKEOUT_SESSION:
            _flags = r.u32()
            if takeout_id is not None:
                self.cluster.active_takeouts.discard(takeout_id)
                self.cluster.active_takeout_owners.pop(takeout_id, None)
            else:
                owned = [
                    tid
                    for tid, owner in self.cluster.active_takeout_owners.items()
                    if owner == auth_key_id
                ]
                if owned:
                    for tid in owned:
                        self.cluster.active_takeouts.discard(tid)
                        self.cluster.active_takeout_owners.pop(tid, None)
                else:
                    self.cluster.active_takeouts.clear()
            return rpc_name, TLWriter().bool(True).build(), None

        return rpc_name, self._rpc_error(400, f"UNIMPLEMENTED_RPC_0x{cid:08X}"), None

    def _build_file_hashes(
        self, f: MockFile, start_offset: int
    ) -> list[tuple[int, int, bytes]]:
        block = 128 * 1024
        aligned = (start_offset // block) * block
        hashes: list[tuple[int, int, bytes]] = []
        off = aligned
        while off < len(f.data) and len(hashes) < 8:
            chunk = f.data[off : off + block]
            digest = hashlib.sha256(chunk).digest()
            if f.cdn_corrupt_hash:
                digest = bytes([digest[0] ^ 0xFF]) + digest[1:]
            hashes.append((off, len(chunk), digest))
            off += block
        return hashes


class MultiDcMockCluster:
    """Manages DC1 (home/RPC), DC2 (RPC + media_only), DC4 (RPC + media_only), and DC203 (CDN)."""

    def __init__(self, *, host: str = "127.0.0.1") -> None:
        self.host = host
        self.state = MockClusterState()
        self.dc1 = _DcEndpointServer(self.state, 1, is_media_only=False, host=host)
        self.dc2 = _DcEndpointServer(self.state, 2, is_media_only=False, host=host)
        self.dc2_media = _DcEndpointServer(self.state, 2, is_media_only=True, host=host)
        self.dc4 = _DcEndpointServer(self.state, 4, is_media_only=False, host=host)
        self.dc4_media = _DcEndpointServer(self.state, 4, is_media_only=True, host=host)
        self.dc203_cdn = _DcEndpointServer(self.state, 203, is_cdn=True, host=host)
        self._servers = [
            self.dc1,
            self.dc2,
            self.dc2_media,
            self.dc4,
            self.dc4_media,
            self.dc203_cdn,
        ]
        self._loop = asyncio.new_event_loop()
        self._thread = threading.Thread(
            target=self._run_loop, name="MultiDcMockCluster", daemon=True
        )
        self._started = False

    def _run_loop(self) -> None:
        asyncio.set_event_loop(self._loop)
        self._loop.run_forever()

    @property
    def faults(self) -> FaultInjector:
        return self.state.faults

    @property
    def public_key_pem(self) -> str:
        return self.state.main_rsa.public_pem

    @property
    def cdn_public_key_pem(self) -> str:
        return self.state.cdn_rsa.public_pem

    @property
    def dc1_endpoint(self) -> str:
        return f"{self.host}:{self.dc1.port}"

    def dc_map_env(self) -> dict[str, str]:
        return {
            "TDL_MTPROTO_ENDPOINT": self.dc1_endpoint,
            "TDL_TEST_DC_PUBKEY": self.public_key_pem,
            "TDL_TEST_CDN_PUBKEY": self.cdn_public_key_pem,
        }

    def start(self) -> MultiDcMockCluster:
        if not self._started:
            self._thread.start()
            self._started = True
        fut = asyncio.run_coroutine_threadsafe(self._async_start(), self._loop)
        fut.result(timeout=10.0)
        return self

    def stop(self) -> None:
        if self._started:
            fut = asyncio.run_coroutine_threadsafe(self._async_stop(), self._loop)
            fut.result(timeout=10.0)
            self._loop.call_soon_threadsafe(self._loop.stop)
            self._thread.join(timeout=5.0)
            self._loop.close()
            self._started = False

    def __enter__(self) -> Self:
        return self.start()

    def __exit__(self, *exc: object) -> None:
        self.stop()

    async def _async_start(self) -> None:
        for srv in self._servers:
            await srv.start()

    async def _async_stop(self) -> None:
        for srv in self._servers:
            await srv.stop()
