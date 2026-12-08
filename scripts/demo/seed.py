"""Demo fixture: a mock Telegram cluster with a few chats and media, plus signed-in
`default` and `work` namespaces in a throwaway home directory.

Used by `record.py`; relies on the e2e harness in `tests/e2e`.
"""

from __future__ import annotations

import os
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "tests" / "e2e"))

from harness._mock_dc_models import MockChannel, MockMessage, MockUser  # noqa: E402
from harness.mock_dc_client import MultiDcMockCluster  # noqa: E402
from helpers_cluster import seed_file  # noqa: E402

MiB = 1024 * 1024


@dataclass(frozen=True)
class Chat:
    id: int
    title: str
    username: str
    group: bool
    files: tuple[tuple[int, str, int], ...]  # (message id, file name, size)


CHATS = (
    Chat(
        2001,
        "Wallpapers 4K · 壁纸",
        "walls",
        False,
        (
            (11, "aurora-borealis.png", 22 * MiB),
            (12, "dunes-at-dusk.jpg", 14 * MiB),
            (13, "kyoto-rain-京都.png", 26 * MiB),
            (14, "nebula-cluster.png", 31 * MiB),
            (15, "alpine-lake.jpg", 9 * MiB),
        ),
    ),
    Chat(2002, "Lecture Recordings", "lectures", False, ((21, "lecture-07-graphs.mp4", 18 * MiB),)),
    Chat(2003, "Synthwave Archive", "synthwave", False, ((8, "night-drive.flac", 12 * MiB),)),
    Chat(2004, "Team Files 团队资料", "team_files", True, ()),
    Chat(2005, "Book Club 读书会", "book_club", True, ()),
)

ALEX = MockUser(id=1001, first_name="Alex", last_name="Demo", username="alex_demo", phone="15550100")
SAM = MockUser(id=1002, access_hash=222233334444, first_name="Sam", last_name="Work",
               username="sam_at_work", phone="15550101")


def demo_env(home: Path, cluster: MultiDcMockCluster) -> dict[str, str]:
    proxy_vars = {"HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"}
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("TDLN_", "TDL_")) and k.upper() not in proxy_vars
    }
    env.update(
        {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "XDG_STATE_HOME": str(home / ".local/state"),
            "XDG_CACHE_HOME": str(home / ".cache"),
            "DBUS_SESSION_BUS_ADDRESS": "",
            "TDLN_DISABLE_KEYRING": "1",
            "TDLN_NO_SYSTEM_PROXY": "1",
            "TDLN_NO_UPDATE_CHECK": "1",
            "TERM": "xterm-256color",
            "COLORTERM": "truecolor",
            "LANG": "C.UTF-8",
            "HISTFILE": "/dev/null",
        }
    )
    env.pop("NO_COLOR", None)
    env.update(cluster.dc_map_env())
    return env


def seed(cluster: MultiDcMockCluster) -> None:
    state = cluster.state
    for idx, chat in enumerate(CHATS):
        state.channels[chat.id] = MockChannel(
            id=chat.id,
            access_hash=900_000 + chat.id,
            title=chat.title,
            username=chat.username,
            megagroup=chat.group,
            broadcast=not chat.group,
            participants=[state.self_user],
        )
        state.messages[chat.id] = [
            MockMessage(id=1, peer_channel_id=chat.id, date=1_700_000_000 + idx, text="welcome")
        ]
        for msg_id, name, size in chat.files:
            mime = "image/png" if name.endswith(".png") else "application/octet-stream"
            seed_file(
                cluster,
                file_id=50_000 + chat.id * 100 + msg_id,
                size=size,
                seed=msg_id,
                file_name=name,
                mime_type=mime,
                chat_id=chat.id,
                msg_id=msg_id,
                date=1_700_000_100 + msg_id,
            )


def login(tdln: Path, env: dict[str, str], cluster: MultiDcMockCluster) -> None:
    for ns, user in (("work", SAM), ("default", ALEX)):
        cluster.state.self_user = user
        args = [str(tdln), "-n", ns, "login", "-T", "code"]
        stdin = f"+{user.phone}\n{cluster.state.expected_phone_code}\n"
        subprocess.run(args, input=stdin.encode(), env=env, check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30)
