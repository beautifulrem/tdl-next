//! Offline synthetic MTProto TCP server, proxy harnesses, and fault-injection
//! testkit for TDL Next.

pub mod crypto_server;
pub mod mock_dc;
pub mod mock_ntp;
pub mod mock_proxy;
pub mod mock_update;

pub use mock_dc::{
    FaultRule, FaultScript, MockAuthConfig, MockChannelSpec, MockChatSpec, MockDcHandle,
    MockForumTopicSpec, MockMessageExtras, MockMessageSpec, MockRequestRecord, MockSentRecord,
    MockTelegramCluster, MockUserSpec, TcpMetricsSnapshot,
};
pub use mock_ntp::MockNtpServer;
pub use mock_proxy::{MockHttpProxy, MockHttpsProxy, MockSocks5Proxy};
pub use mock_update::{MockUpdateFaults, MockUpdateServer};
