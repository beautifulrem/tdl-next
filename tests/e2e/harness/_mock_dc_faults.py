from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass
from typing import Any

from harness._mock_dc_models import _ControlHttpClient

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


def _normalize_action(action: str) -> str:
    if action in _ACTION_MAP:
        return _ACTION_MAP[action]
    raise ValueError(f"Unsupported fault action {action!r}")


@dataclass
class FaultRule:
    rpc_name: str
    action: str = "rpc_error"
    error_code: int = 400
    error_message: str = ""
    dc_id: int | None = None
    remaining: int | None = 1
    stall_seconds: float = 0.0
    participant_filter: str | int | list[str | int] | None = None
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
            payload["participant_filter"] = self.participant_filter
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

    def _wait(self, rpc_name: str, message: str, times: int) -> None:
        self.add_rule(
            FaultRule(rpc_name, error_code=420, error_message=message, remaining=times)
        )

    def inject_flood_wait(
        self, rpc_name: str, seconds: int = 1, times: int = 1
    ) -> None:
        self._wait(rpc_name, f"FLOOD_WAIT_{seconds}", times)

    def inject_flood_premium_wait(
        self, rpc_name: str, seconds: int = 1, times: int = 1
    ) -> None:
        self._wait(rpc_name, f"FLOOD_PREMIUM_WAIT_{seconds}", times)

    def inject_takeout_init_delay(self, seconds: int = 1, times: int = 1) -> None:
        self._wait("account.initTakeoutSession", f"TAKEOUT_INIT_DELAY_{seconds}", times)

    def inject_file_reference_expired(self, times: int = 1) -> None:
        self.add_rule(
            FaultRule(
                "upload.getFile",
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
        self.add_rule(
            FaultRule(
                rpc_name="channels.getParticipants",
                error_code=403,
                error_message="CHAT_ADMIN_REQUIRED",
                remaining=times,
                participant_filter=list(filters) if filters else None,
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
        times: int | None = 1,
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
