//! Offline synthetic MTProto TCP server, proxy harnesses, and fault-injection
//! testkit for TDL Next.

pub mod control_http;
pub mod crypto_server;
pub mod in_mem_backend;
pub mod mock_dc;
pub mod mock_ntp;
pub mod mock_proxy;
pub mod mock_update;
pub mod mp4;

pub use control_http::{ControlServer, ControlStartupInfo};
pub use in_mem_backend::{
    InMemBackend, InMemFaultConfig, InMemHooks, deterministic_byte, fill_deterministic,
};
pub use mock_dc::{
    FaultRule, FaultScript, GenericFaultAction, GenericFaultRule, GetFileRecord, MockAuditEntry,
    MockAuthConfig, MockChannelSpec, MockChannelStateDto, MockChatSpec, MockClusterStateSnapshot,
    MockDcHandle, MockFileSeedOptions, MockForumTopicSpec, MockMessageExtras, MockMessageSpec,
    MockRequestRecord, MockSelfUserDto, MockSentEntity, MockSentRecord, MockTelegramCluster,
    MockUserSpec, TcpMetricsSnapshot,
};
pub use mock_ntp::MockNtpServer;
pub use mock_proxy::{MockHttpProxy, MockHttpsProxy, MockSocks5Proxy};
pub use mock_update::{MockUpdateFaults, MockUpdateServer, release_workflow_assets};
