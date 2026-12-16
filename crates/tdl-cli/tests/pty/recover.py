import os
import subprocess
import sys
import tempfile

from helpers import assert_termios_restored, read_output, terminal

TDL = sys.argv[1]

with tempfile.TemporaryDirectory() as root:
    src_data = os.path.join(root, "src_data")
    dst_data = os.path.join(root, "dst_data")
    enc_file = os.path.join(root, "vault.backup.tdln.enc")
    env = os.environ.copy()
    env["HOME"] = root
    env["NO_COLOR"] = "1"
    env.pop("TDLN_BACKUP_PASSPHRASE", None)

    # Create an encrypted backup non-interactively
    env_src = env.copy()
    env_src["TDLN_DATA_DIR"] = src_data
    res_bk = subprocess.run(
        [TDL, "backup", "-d", enc_file, "--passphrase", "s3cr3t-pass"],
        check=False,
        capture_output=True,
        env=env_src,
        timeout=15.0,
    )
    assert res_bk.returncode == 0, f"backup failed: {res_bk.stderr!r}"

    # Recover interactively over PTY WITHOUT --passphrase flag
    env["TDLN_DATA_DIR"] = dst_data
    with terminal(
        [TDL, "recover", "-f", enc_file, "--json"], env, capture_stdout=True
    ) as (proc, master):
        buf = read_output(master, proc, 15.0, b"passphrase")
        os.write(master, b"s3cr3t-pass\r")
        buf += read_output(master, proc, 15.0)
        proc.communicate(timeout=10.0)
        assert_termios_restored(master)

    assert proc.returncode == 0, f"recover failed rc={proc.returncode} stderr={buf!r}"
    assert b"s3cr3t-pass" not in buf, f"passphrase echoed onto PTY: {buf!r}"
