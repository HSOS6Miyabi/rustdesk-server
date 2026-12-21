//! Durable non-managed force-relay configuration with an explicit boot floor.
use crate::database::Database;
use crate::force_relay_state::SaveState;
use hbb_common::{tokio::sync::Mutex, ResultType};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UpdateError {
    StartupFloor,
    SaveUnconfirmed,
}

impl UpdateError {
    pub(crate) fn message(&self) -> &'static str {
        match self {
            Self::StartupFloor => "Force relay is required by startup configuration; not changed\n",
            Self::SaveUnconfirmed => {
                "Force relay configuration was not confirmed saved; not applied in this process\n"
            }
        }
    }
}

pub(crate) struct ForceRelaySettings {
    boot_floor: bool,
    confirmed: Mutex<SaveState>,
}

impl ForceRelaySettings {
    pub(crate) async fn load(
        db: &Database,
        managed: bool,
        boot_floor: bool,
    ) -> ResultType<Option<Self>> {
        if managed {
            return Ok(None);
        }
        let saved = db.load_force_relay_settings(boot_floor).await?;
        Ok(Some(Self {
            boot_floor,
            confirmed: Mutex::new(SaveState::new(boot_floor, saved)),
        }))
    }

    pub(crate) async fn initial(&self) -> bool {
        self.confirmed.lock().await.initial()
    }

    pub(crate) async fn save_and_apply(
        &self,
        db: &Database,
        requested: bool,
        current: &AtomicBool,
    ) -> Result<(), UpdateError> {
        let mut confirmed = self.confirmed.lock().await;
        if !confirmed.permits(requested) {
            return Err(UpdateError::StartupFloor);
        }
        if confirmed.begin_save(requested) {
            db.save_force_relay_settings(self.boot_floor, requested)
                .await
                .map_err(|_| UpdateError::SaveUnconfirmed)?;
            confirmed.confirm(requested);
        }
        // No await between confirmed commit and the existing atomic assignment.
        current.store(requested, Ordering::SeqCst);
        Ok(())
    }
}
