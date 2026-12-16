use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use grammers_mtproto::{mtp, transport};
use grammers_mtsender::{Sender, ServerAddr};
use grammers_tl_types as tl;
use tokio::sync::RwLock;
use zeroize::Zeroizing;

mod fetch;
mod keys;
use super::dh_rsa::RsaPublicKeyEntry;
use super::verify::CdnHashCache;
use crate::error::ProtocolError;
use crate::types::FileHashEntry;

type CdnSenderPoolKey = (i32, SocketAddr);
type CdnSender = Sender<transport::Full, mtp::Encrypted>;

#[derive(Clone)]
struct CachedCdnAuthKey {
    generation: u64,
    key: Zeroizing<[u8; 256]>,
}

struct PooledCdnSender {
    generation: u64,
    sender: CdnSender,
}

struct CdnSenderPool {
    proxy_url: Option<Zeroizing<String>>,
    epoch: u64,
    senders: HashMap<CdnSenderPoolKey, Vec<PooledCdnSender>>,
}

struct CheckedOutSender<'a> {
    client: &'a CdnClient,
    pool_key: CdnSenderPoolKey,
    sender: Option<CdnSender>,
    key_gen: u64,
    pool_epoch: u64,
    initialized: bool,
    recycle: bool,
}

impl CheckedOutSender<'_> {
    fn sender_mut(&mut self) -> &mut CdnSender {
        self.sender.as_mut().expect("checked-out sender missing")
    }
}

impl Drop for CheckedOutSender<'_> {
    fn drop(&mut self) {
        if self.recycle
            && let Some(sender) = self.sender.take()
        {
            self.client.return_cdn_sender_sync(
                self.pool_key,
                self.key_gen,
                self.pool_epoch,
                sender,
            );
        }
    }
}

/// Manages untrusted CDN DC connections, RSA+DH key exchange, AES-256-CTR decryption,
/// SHA-256 `FileHash` verification, `reuploadCdnFile`, and master-DC fallback.
pub(crate) struct CdnClient {
    api_id: i32,
    test_cdn_key: Option<Arc<RsaPublicKeyEntry>>,
    reconnect_timeout: Option<Duration>,
    cdn_keys: RwLock<HashMap<i32, Vec<Arc<RsaPublicKeyEntry>>>>,
    cdn_auth_keys: RwLock<HashMap<i32, CachedCdnAuthKey>>,
    next_auth_key_gen: AtomicU64,
    cdn_init_locks: crate::dc_locks::DcLocks,
    cdn_senders: std::sync::Mutex<CdnSenderPool>,
    shut_down: AtomicBool,
    cdn_hash_cache: std::sync::Mutex<CdnHashCache>,
}

impl CdnClient {
    pub(crate) fn new(
        api_id: i32,
        test_cdn_key: Option<Arc<RsaPublicKeyEntry>>,
        reconnect_timeout: Option<Duration>,
        proxy_url: Option<Zeroizing<String>>,
    ) -> Self {
        Self {
            api_id,
            test_cdn_key,
            reconnect_timeout,
            cdn_keys: RwLock::new(HashMap::new()),
            cdn_auth_keys: RwLock::new(HashMap::new()),
            next_auth_key_gen: AtomicU64::new(1),
            cdn_init_locks: crate::dc_locks::DcLocks::default(),
            cdn_senders: std::sync::Mutex::new(CdnSenderPool {
                proxy_url,
                epoch: 0,
                senders: HashMap::new(),
            }),
            shut_down: AtomicBool::new(false),
            cdn_hash_cache: std::sync::Mutex::new(CdnHashCache::default()),
        }
    }

    fn ensure_open(&self) -> Result<(), ProtocolError> {
        if self.shut_down.load(Ordering::Acquire) {
            return Err(ProtocolError::TransientDisconnect(
                "backend shut down".to_string(),
            ));
        }
        Ok(())
    }

    fn lock_senders(&self) -> std::sync::MutexGuard<'_, CdnSenderPool> {
        self.cdn_senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn set_proxy_url(&self, proxy_url: Option<Zeroizing<String>>) {
        let mut pool = self.lock_senders();
        pool.proxy_url = proxy_url;
        pool.epoch = pool.epoch.wrapping_add(1);
        pool.senders.clear();
    }

    pub(crate) fn shutdown(&self) {
        self.shut_down.store(true, Ordering::Release);
        let mut pool = self.lock_senders();
        pool.epoch = pool.epoch.wrapping_add(1);
        pool.senders.clear();
    }

    fn lock_hash_cache(&self) -> std::sync::MutexGuard<'_, CdnHashCache> {
        self.cdn_hash_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn return_cdn_sender_sync(
        &self,
        pool_key: CdnSenderPoolKey,
        generation: u64,
        pool_epoch: u64,
        sender: CdnSender,
    ) {
        let Ok(keys) = self.cdn_auth_keys.try_read() else {
            return;
        };
        if keys
            .get(&pool_key.0)
            .is_none_or(|entry| entry.generation != generation)
        {
            return;
        }
        let mut pool = self.lock_senders();
        if self.shut_down.load(Ordering::Acquire) || pool.epoch != pool_epoch {
            return;
        }
        let entry = pool.senders.entry(pool_key).or_default();
        if entry.len() < 16 {
            entry.push(PooledCdnSender { generation, sender });
        }
    }
}

pub(crate) fn convert_tl_hashes(raw: Vec<tl::enums::FileHash>) -> Vec<FileHashEntry> {
    raw.into_iter()
        .filter_map(|tl::enums::FileHash::Hash(h)| {
            let hash: [u8; 32] = h.hash.try_into().ok()?;
            Some(FileHashEntry {
                offset: u64::try_from(h.offset).ok()?,
                limit: h.limit,
                hash,
            })
        })
        .collect()
}

pub(crate) fn make_server_addr(addr: SocketAddr, proxy_url: Option<&str>) -> ServerAddr {
    match proxy_url {
        Some(proxy) => ServerAddr::Proxied {
            address: addr,
            proxy: proxy.to_string(),
        },
        None => ServerAddr::Tcp { address: addr },
    }
}

#[cfg(test)]
mod tests;
