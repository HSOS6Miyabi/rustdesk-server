//! Durable, instance-local manual relay configuration, never a managed feed or access policy.
use crate::database::Database;
use hbb_common::{sodiumoxide::crypto::hash::sha256, tokio::sync::Mutex, ResultType};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ManualRelayUpdateError {
    ValidationFailed,
    SaveUnconfirmed,
    SavedApplicationUnconfirmed,
}

impl ManualRelayUpdateError {
    pub(crate) fn message(&self) -> &'static str {
        match self {
            Self::ValidationFailed => "Manual relay configuration was not validated; not applied\n",
            Self::SaveUnconfirmed => {
                "Manual relay configuration was not confirmed saved; not applied in this process\n"
            }
            Self::SavedApplicationUnconfirmed => {
                "Manual relay configuration saved; application was not confirmed\n"
            }
        }
    }
}

pub(crate) struct ManualRelaySettings {
    fingerprint: [u8; 32],
    saved: Mutex<Option<Vec<String>>>,
}

impl ManualRelaySettings {
    /// The existing managed mode has no interaction with this table.
    pub(crate) async fn load(
        db: &Database,
        managed: bool,
        boot_config: &str,
    ) -> ResultType<Option<Self>> {
        if managed {
            return Ok(None);
        }
        let fingerprint = sha256::hash(boot_config.as_bytes()).0;
        let saved = db.load_manual_relay_settings(&fingerprint).await?;
        Ok(Some(Self {
            fingerprint,
            saved: Mutex::new(saved),
        }))
    }

    pub(crate) async fn saved(&self) -> Option<Vec<String>> {
        self.saved.lock().await.clone()
    }

    /// Serialize the existing manual administrator operations through durable commit
    /// and the caller's enqueue. No database query occurs for an identical saved list.
    pub(crate) async fn save_and_publish<P, F>(
        &self,
        db: &Database,
        prepare: P,
        publish: F,
    ) -> Result<(), ManualRelayUpdateError>
    where
        P: std::future::Future<Output = ResultType<Vec<String>>>,
        F: FnOnce(Vec<String>) -> ResultType<()>,
    {
        let mut saved = self.saved.lock().await;
        let servers = prepare
            .await
            .map_err(|_| ManualRelayUpdateError::ValidationFailed)?;
        if saved.as_ref() != Some(&servers) {
            db.save_manual_relay_settings(&self.fingerprint, &servers)
                .await
                .map_err(|_| ManualRelayUpdateError::SaveUnconfirmed)?;
            *saved = Some(servers.clone());
        }
        publish(servers).map_err(|_| ManualRelayUpdateError::SavedApplicationUnconfirmed)
    }
}
