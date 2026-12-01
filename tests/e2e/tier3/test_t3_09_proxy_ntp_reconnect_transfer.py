"""Tier 3 Pair 9: Proxy (SOCKS5 / HTTPS strict TLS) + NTP Skew + `--reconnect-timeout` + Transfer."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest

from harness.mock_dc_client import (
    MockHttpProxyServer,
    MultiDcMockCluster,
)
from helpers_cluster import (
    bootstrap_authenticated_cluster,
    seed_file,
)
from helpers_state import assert_no_secrets_in_tree

if TYPE_CHECKING:
    from conftest import Sandbox
    from harness.cli import TdlRunner

pytestmark = pytest.mark.tier3


@pytest.mark.feature("F09", "F15", "F19")
def test_t3_https_proxy_self_signed_tls_rejected_during_transfer(
    runner: TdlRunner,
    sandbox: Sandbox,
) -> None:
    """HTTPS proxy with untrusted self-signed cert is rejected strictly without secret leaks."""
    dl_dir = sandbox.workdir / "https_tls_reject"
    dl_dir.mkdir(parents=True, exist_ok=True)

    with (
        MultiDcMockCluster() as cluster,
        MockHttpProxyServer(use_tls=True) as https_proxy,
    ):
        env = bootstrap_authenticated_cluster(runner, cluster)
        seed_file(
            cluster,
            file_id=30902,
            dc_id=2,
            size=32_768,
            seed=382,
            msg_id=11,
            file_name="tls_fail.bin",
        )

        res = runner.run(
            [
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "--proxy",
                https_proxy.url,
                "--reconnect-timeout",
                "3s",
                "-d",
                str(dl_dir),
            ],
            env=env,
            timeout=15.0,
        )
        assert res.returncode != 0
        assert len(https_proxy.accepted_targets) == 0
        assert list(dl_dir.iterdir()) == []
        assert "panicked at" not in (res.stdout + res.stderr).lower()

        auth_key_hexes = [ak.hex() for ak in cluster.state.auth_keys.values()]
        for ak_hex in auth_key_hexes:
            assert ak_hex not in res.stdout
            assert ak_hex not in res.stderr
        assert_no_secrets_in_tree(sandbox.root, auth_key_hexes)
