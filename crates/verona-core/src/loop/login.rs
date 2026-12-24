//! Bind one host-approved login environment to a running session (#176).
//!
//! A failure is told once, when it is found out: the log gets its kind, and
//! the clients get a notice with the reason (#1360).

use super::{
    ActorRef, AgentLoop, EnvironmentHandle, EventDraft, LoopError, Payload, Session, SessionError,
    read_object,
};
use verona_exec::{
    login::{LoginError, LoginSnapshot},
    shell_tool::SharedEnvironment,
};
use verona_log::{
    Loggable, RenderResult, Visible,
    policy::{Public, Rules},
};
use verona_model::event::SnapshotRecorded;
use verona_protocol::event::{Ephemeral, Notice};

const SOURCE: &str = "shell:login";

// The sources of the error can name the user's shell. The log gets the kind
// that the journal records, or that the time limit passed, and the kind and
// number of the system's error.
struct CaptureFailure<'a>(&'a LoginError);

impl Loggable for CaptureFailure<'_> {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        match self.0.kind() {
            Some(cause) => out.child(&cause)?,
            None => out.text("TimedOut")?,
        }
        if let Some(system) = self.0.io_error() {
            out.text(": ")?;
            out.child(system)?;
        }
        Ok(())
    }
}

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
        let id = self.session.id();
        if let Some(Some(binding)) = self
            .steering
            .wait(
                &mut self.session,
                None,
                environment.session_login(id, previous.clone()),
            )
            .await
        {
            // Compare what was read, not its digest. A newer Verona can have
            // recorded a cause that this one does not know.
            if previous.as_ref() != Some(&binding.snapshot) {
                record(&mut self.session, &binding.snapshot)?;
            }
            self.setup.environment = Some(EnvironmentHandle::new(binding.environment));
            if let Some(failure) = &binding.failure {
                self.report_login(failure);
            }
        }
        Ok(())
    }

    fn report_login(&self, error: &LoginError) {
        verona_log::warn!("no login environment; commands keep Verona's own environment";
            failure = CaptureFailure(error));
        let text = format!(
            "Commands in this session do not get the toolchain paths from your login shell: {}. \
             Start a new session to try again.",
            reason(error)
        );
        self.events
            .preview(&self.session, Ephemeral::Notice(Notice::warning(text)));
    }
}

/// Why, without the sources that can name a path.
fn reason(error: &LoginError) -> String {
    match error.io_error() {
        // Only an error without a number can carry a text of its own.
        Some(system) if system.raw_os_error().is_none() => format!("{error}: {}", system.kind()),
        Some(system) => format!("{error}: {system}"),
        None => error.to_string(),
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

#[cfg(test)]
mod tests;
