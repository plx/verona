//! Bind one host-approved login environment to a running session (#176).

use super::{
    ActorRef, AgentLoop, EnvironmentHandle, EventDraft, LoopError, Payload, Session, SessionError,
    read_object,
};
use verona_exec::{login::LoginSnapshot, shell_tool::SharedEnvironment};
use verona_model::event::SnapshotRecorded;

const SOURCE: &str = "shell:login";

impl AgentLoop {
    pub(super) async fn bind_login(&mut self) -> Result<(), LoopError> {
        let Some(environment) = self
            .setup
            .environment
            .as_ref()
            .and_then(EnvironmentHandle::downcast_ref::<SharedEnvironment>)
        else {
            return Ok(());
        };
        let previous = self
            .session
            .state()
            .snapshots
            .get(SOURCE)
            .copied()
            .map(|reference| read_object(&self.session, reference))
            .transpose()?;
        // Persist intent before invoking startup code. An interruption or
        // crash leaves a record that prevents retrying arbitrary side effects.
        if previous.is_none() {
            if !environment.probes_login() {
                return Ok(());
            }
            record(&mut self.session, &LoginSnapshot::Started)?;
        }
        let id = self.session.id().to_string();
        if let Some(Some(binding)) = self
            .steering
            .wait(
                &mut self.session,
                None,
                environment.session_login(&id, previous),
            )
            .await
        {
            record(&mut self.session, &binding.snapshot)?;
            self.setup.environment = Some(EnvironmentHandle::new(binding.environment));
        }
        Ok(())
    }
}

fn record(session: &mut Session, snapshot: &LoginSnapshot) -> Result<(), SessionError> {
    let snapshot_ref = session.put_json(snapshot)?;
    let previous_ref = session.state().snapshots.get(SOURCE).copied();
    if previous_ref != Some(snapshot_ref) {
        session.commit(vec![EventDraft::new(
            session.next_id(),
            ActorRef::Harness,
            Payload::SnapshotRecorded(SnapshotRecorded {
                source: SOURCE.to_owned(),
                snapshot_ref,
                previous_ref,
            }),
        )])?;
    }
    Ok(())
}
