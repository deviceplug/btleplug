use super::adapter::Adapter;
use super::session_state::SessionState;
use crate::{Result, api};
use async_trait::async_trait;
use bluez_async::BluetoothSession;

/// Implementation of [api::Manager](crate::api::Manager).
#[derive(Clone, Debug)]
pub struct Manager {
    session: BluetoothSession,
    state: SessionState,
}

impl Manager {
    pub async fn new() -> Result<Self> {
        let (_, session) = BluetoothSession::new().await?;
        let events = session.event_stream().await?;
        let state = SessionState::spawn_link_loss_watcher(events);
        Ok(Self { session, state })
    }
}

#[async_trait]
impl api::Manager for Manager {
    type Adapter = Adapter;

    async fn adapters(&self) -> Result<Vec<Adapter>> {
        let adapters = self.session.get_adapters().await?;
        Ok(adapters
            .into_iter()
            .map(|adapter| Adapter::new(self.session.clone(), self.state.clone(), adapter.id))
            .collect())
    }
}
