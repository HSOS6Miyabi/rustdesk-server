use crate::common::*;
use crate::database;
use hbb_common::{
    bytes::Bytes,
    log,
    rendezvous_proto::*,
    tokio::sync::{Mutex, OwnedRwLockWriteGuard, RwLock},
    ResultType,
};
use serde_derive::{Deserialize, Serialize};
use std::{collections::{HashMap, VecDeque}, net::SocketAddr, sync::Arc, time::Instant};

type IpBlockMap = HashMap<String, ((VecDeque<Instant>, Instant), (HashMap<String, Instant>, Instant))>;
type UserStatusMap = HashMap<Vec<u8>, Arc<(Option<Vec<u8>>, bool)>>;
type IpChangesMap = HashMap<String, (Instant, HashMap<String, i32>)>;
lazy_static::lazy_static! {
    pub(crate) static ref IP_BLOCKER: Mutex<IpBlockMap> = Default::default();
    pub(crate) static ref USER_STATUS: RwLock<UserStatusMap> = Default::default();
    pub(crate) static ref IP_CHANGES: Mutex<IpChangesMap> = Default::default();
}
pub const IP_CHANGE_DUR: u64 = 180;
pub const IP_CHANGE_DUR_X2: u64 = IP_CHANGE_DUR * 2;
pub const DAY_SECONDS: u64 = 3600 * 24;
pub const IP_BLOCK_DUR: u64 = 60;
// Same bound as the Pro server: a longer id is not a normal RustDesk id or hostname,
// and every peer entry and punch-request record keeps its own copy.
pub const MAX_PEER_ID_LEN: usize = 253;

pub(crate) fn record_registration(
    recent: &mut VecDeque<Instant>, now: Instant, window_seconds: u64, limit: usize,
) -> bool {
    // Heartbeats need not go silent for an entire window before old requests age out.
    while recent.front().is_some_and(|at| now.duration_since(*at).as_secs() >= window_seconds) {
        recent.pop_front();
    }
    if recent.len() >= limit {
        return false;
    }
    recent.push_back(now);
    true
}

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub(crate) struct PeerInfo {
    #[serde(default)]
    pub(crate) ip: String,
}

pub(crate) struct Peer {
    pub(crate) socket_addr: SocketAddr,
    pub(crate) last_reg_time: Instant,
    pub(crate) ws_lifetime: Option<std::sync::Weak<()>>,
    pub(crate) guid: Vec<u8>,
    pub(crate) uuid: Bytes,
    pub(crate) pk: Bytes,
    // pub(crate) user: Option<Vec<u8>>,
    pub(crate) info: PeerInfo,
    // pub(crate) disabled: bool,
    pub(crate) reg_pk: VecDeque<Instant>,
}

impl Default for Peer {
    fn default() -> Self {
        Self {
            socket_addr: "0.0.0.0:0".parse().unwrap(),
            last_reg_time: get_expired_time(),
            ws_lifetime: None,
            guid: Vec::new(),
            uuid: Bytes::new(),
            pk: Bytes::new(),
            info: Default::default(),
            // user: None,
            // disabled: false,
            reg_pk: VecDeque::new(),
        }
    }
}

pub(crate) type LockPeer = Arc<RwLock<Peer>>;

#[derive(Clone)]
pub(crate) struct PeerMap {
    map: Arc<RwLock<HashMap<String, LockPeer>>>,
    pub(crate) db: database::Database,
}

impl PeerMap {
    pub(crate) async fn new() -> ResultType<Self> {
        let db = get_arg_opt("DB_URL").unwrap_or_else(|| {
            let mut db = "db_v2.sqlite3".to_owned();
            #[cfg(all(windows, not(debug_assertions)))]
            {
                if let Some(path) = hbb_common::config::Config::icon_path().parent() {
                    db = format!("{}\\{}", path.to_str().unwrap_or("."), db);
                }
            }
            #[cfg(not(windows))]
            {
                db = format!("./{db}");
            }
            db
        });
        log::info!("DB_URL={}", db);
        let pm = Self {
            map: Default::default(),
            db: database::Database::new(&db).await?,
        };
        Ok(pm)
    }

    #[inline]
    pub(crate) async fn update_pk(
        &self,
        id: &str,
        peer: &mut Peer,
        uuid: Bytes,
        pk: Bytes,
        ip: String,
    ) -> register_pk_response::Result {
        let info = PeerInfo { ip };
        let info_str = serde_json::to_string(&info).unwrap_or_default();
        // Publish the new identity and its live route only after SQLite commits.
        // Otherwise the next registration can look unchanged and silently skip a retry.
        if peer.guid.is_empty() {
            match self.db.insert_peer(id, &uuid, &pk, &info_str).await {
                Err(err) => {
                    // Never retain an uncommitted placeholder after an insert error.
                    // Registration waiters recheck membership after taking the lock.
                    self.map.write().await.remove(id);
                    log::error!("db.insert_peer failed: {}", err);
                    return register_pk_response::Result::SERVER_ERROR;
                }
                Ok(guid) => peer.guid = guid,
            }
        } else if let Err(err) = self.db.update_pk(&peer.guid, id, &pk, &info_str).await {
            log::error!("db.update_pk failed: {}", err);
            return register_pk_response::Result::SERVER_ERROR;
        }
        peer.uuid = uuid;
        peer.pk = pk;
        peer.info = info;
        register_pk_response::Result::OK
    }

    #[inline]
    pub(crate) async fn get(&self, id: &str) -> Option<LockPeer> {
        self.load(id).await.unwrap_or_else(|err| {
            log::error!("db.get_peer failed: {}", err);
            None
        })
    }

    async fn load(&self, id: &str) -> ResultType<Option<LockPeer>> {
        if let Some(peer) = self.get_in_memory(id).await {
            return Ok(Some(peer));
        }
        let Some(v) = self.db.get_peer(id).await? else {
            return Ok(None);
        };
        // Another lookup may have loaded and activated this peer during I/O.
        let mut map = self.map.write().await;
        let current = map.entry(id.to_owned()).or_insert_with(|| {
            Arc::new(RwLock::new(Peer {
                guid: v.guid,
                uuid: v.uuid.into(),
                pk: v.pk.into(),
                info: serde_json::from_str::<PeerInfo>(&v.info).unwrap_or_default(),
                ..Default::default()
            }))
        });
        Ok(Some(current.clone()))
    }

    #[inline]
    pub(crate) async fn registration(&self, id: &str) -> ResultType<OwnedRwLockWriteGuard<Peer>> {
        loop {
            let peer = match self.load(id).await? {
                Some(peer) => peer,
                None => self.map.write().await.entry(id.to_owned()).or_default().clone(),
            };
            // Hold only this peer's writer across SQLite. A failed first insert
            // removes its placeholder, so a waiter must not write to a detached peer.
            let guard = peer.clone().write_owned().await;
            if self.map.read().await.get(id).is_some_and(|p| Arc::ptr_eq(p, &peer)) {
                return Ok(guard);
            }
        }
    }

    #[inline]
    pub(crate) async fn get_in_memory(&self, id: &str) -> Option<LockPeer> {
        self.map.read().await.get(id).cloned()
    }

    #[inline]
    pub(crate) async fn is_in_memory(&self, id: &str) -> bool {
        self.map.read().await.contains_key(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio;

    #[test]
    fn regular_registration_heartbeats_age_out_without_a_quiet_period() {
        let start = Instant::now();
        let mut by_peer = VecDeque::new();
        let mut by_address = VecDeque::new();
        for i in 0..100 {
            let now = start + std::time::Duration::from_secs(i * 5);
            assert!(record_registration(&mut by_peer, now, 6, 3));
            assert!(record_registration(&mut by_address, now, IP_BLOCK_DUR, 31));
        }
        assert_eq!(by_peer.len(), 2);
        assert_eq!(by_address.len(), 12);
        let now = start + std::time::Duration::from_secs(495);
        assert!(record_registration(&mut by_peer, now, 6, 3));
        assert!(!record_registration(&mut by_peer, now, 6, 3));
        assert!(record_registration(&mut by_peer, now + std::time::Duration::from_secs(1), 6, 3));
    }

    #[tokio::test]
    async fn failed_insert_drops_the_placeholder_and_waiters_reload_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let map = PeerMap {
            map: Default::default(),
            db: database::Database::new(dir.path().join("test.db").to_str().unwrap()).await.unwrap(),
        };
        let id = "concurrent-insert";
        let mut first = map.registration(id).await.unwrap();
        // Another writer committed before the initial insert.
        map.db.insert_peer(id, b"existing", b"persisted", "{}").await.unwrap();
        let retry = map.registration(id);
        hbb_common::futures::pin_mut!(retry);
        assert!(hbb_common::futures::poll!(&mut retry).is_pending());
        assert_eq!(
            map.update_pk(id, &mut first,
                          Bytes::from_static(b"new"), Bytes::from_static(b"new"), "127.0.0.1".into()).await,
            register_pk_response::Result::SERVER_ERROR
        );
        assert!(!map.is_in_memory(id).await);
        drop(first);
        let current = retry.await.unwrap();
        assert_eq!(current.uuid.as_ref(), b"existing");
        assert_eq!(current.pk.as_ref(), b"persisted");
    }
}
