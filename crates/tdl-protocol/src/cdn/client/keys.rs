use grammers_tl_types as tl;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use zeroize::Zeroizing;

use super::{CachedCdnAuthKey, CdnClient, make_server_addr};
use crate::cdn::dh_rsa::{RsaPublicKeyEntry, generate_auth_key_with_rsa};
use crate::error::ProtocolError;
use crate::grammers_backend::{MainHandle, invoke_dc_with_timeout, tag_flood_dc};

impl CdnClient {
    async fn ensure_cdn_keys(
        &self,
        main_handle: &MainHandle,
        home_dc: i32,
        cdn_dc_id: i32,
        force_refresh: bool,
    ) -> Result<Vec<Arc<RsaPublicKeyEntry>>, ProtocolError> {
        if !force_refresh {
            let guard = self.cdn_keys.read().await;
            if let Some(keys) = guard.get(&cdn_dc_id)
                && !keys.is_empty()
            {
                return Ok(keys.clone());
            }
        }

        let tl::enums::CdnConfig::Config(cfg) = invoke_dc_with_timeout(
            main_handle,
            home_dc,
            &tl::functions::help::GetCdnConfig {},
            self.reconnect_timeout,
        )
        .await
        .map_err(|e| tag_flood_dc(e, home_dc))?;

        let mut map: HashMap<i32, Vec<Arc<RsaPublicKeyEntry>>> = HashMap::new();
        for tl::enums::CdnPublicKey::Key(pk) in cfg.public_keys {
            if let Ok(parsed) = RsaPublicKeyEntry::from_pem(&pk.public_key) {
                map.entry(pk.dc_id).or_default().push(Arc::new(parsed));
            }
        }
        if let Some(ref test_key) = self.test_cdn_key {
            let entry = map.entry(cdn_dc_id).or_default();
            if !entry.iter().any(|k| k.fingerprint == test_key.fingerprint) {
                entry.push(Arc::clone(test_key));
            }
        }

        let mut guard = self.cdn_keys.write().await;
        guard.extend(map);
        guard.get(&cdn_dc_id).cloned().ok_or_else(|| {
            ProtocolError::ProtocolViolation(format!("no CDN RSA public keys for DC {cdn_dc_id}"))
        })
    }

    pub(super) async fn store_auth_key(
        &self,
        dc_id: i32,
        key: Zeroizing<[u8; 256]>,
    ) -> CachedCdnAuthKey {
        let generation = self.next_auth_key_gen.fetch_add(1, Ordering::Relaxed);
        let entry = CachedCdnAuthKey { generation, key };
        self.cdn_auth_keys
            .write()
            .await
            .insert(dc_id, entry.clone());
        entry
    }

    pub(super) async fn invalidate_cdn_auth_key(&self, dc_id: i32, failed_gen: u64) {
        // Hold `cdn_auth_keys` write lock across sender eviction so `return_cdn_sender_sync`
        // (which holds the read lock) cannot re-insert a stale-generation sender.
        let mut keys = self.cdn_auth_keys.write().await;
        if keys
            .get(&dc_id)
            .is_some_and(|entry| entry.generation == failed_gen)
        {
            keys.remove(&dc_id);
        }
        let mut pool = self.lock_senders();
        pool.senders.retain(|&(key_dc_id, _), senders| {
            if key_dc_id == dc_id {
                senders.retain(|s| s.generation != failed_gen);
            }
            !senders.is_empty()
        });
    }

    pub(super) async fn get_or_generate_auth_key(
        &self,
        main_handle: &MainHandle,
        home_dc: i32,
        cdn_dc_id: i32,
        cdn_addr: SocketAddr,
        proxy_url: Option<&str>,
    ) -> Result<CachedCdnAuthKey, ProtocolError> {
        self.ensure_open()?;
        if let Some(key) = self.cdn_auth_keys.read().await.get(&cdn_dc_id).cloned() {
            return Ok(key);
        }

        let _guard = self.cdn_init_locks.lock(cdn_dc_id).await;
        self.ensure_open()?;
        if let Some(key) = self.cdn_auth_keys.read().await.get(&cdn_dc_id).cloned() {
            return Ok(key);
        }

        let keys = self
            .ensure_cdn_keys(main_handle, home_dc, cdn_dc_id, false)
            .await?;
        let server_addr = make_server_addr(cdn_addr, proxy_url);
        let auth_key =
            match generate_auth_key_with_rsa(server_addr.clone(), &keys, self.reconnect_timeout)
                .await
            {
                Ok(key) => key,
                Err(ProtocolError::ProtocolViolation(ref msg))
                    if msg.contains("RSA fingerprints") =>
                {
                    // CDN DC may have rotated its RSA key; refresh help.getCdnConfig once.
                    self.cdn_keys.write().await.remove(&cdn_dc_id);
                    let refreshed = self
                        .ensure_cdn_keys(main_handle, home_dc, cdn_dc_id, true)
                        .await?;
                    generate_auth_key_with_rsa(server_addr, &refreshed, self.reconnect_timeout)
                        .await
                        .map_err(|e| tag_flood_dc(e, cdn_dc_id))?
                }
                Err(e) => return Err(tag_flood_dc(e, cdn_dc_id)),
            };

        Ok(self.store_auth_key(cdn_dc_id, auth_key).await)
    }
}
