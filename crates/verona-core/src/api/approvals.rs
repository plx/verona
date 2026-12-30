//! Active approval questions for a session (#116). Removing an approval
//! future on timeout or interruption also withdraws its unanswered question.

use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard},
};

use async_trait::async_trait;
use tokio::sync::{oneshot, watch};
use verona_permissions::approval::{
    ApprovalDecision, ApprovalRequest, Approver, ApproverUnavailable, RememberScope,
};
use verona_protocol::command::{ApprovalAnswer, RememberScope as ClientScope};
use verona_types::ApprovalId;

/// The unanswered questions, each with the channel that takes its answer.
type Questions = BTreeMap<ApprovalId, (ApprovalRequest, oneshot::Sender<ApprovalDecision>)>;

#[derive(Debug, Default)]
pub(super) struct Approvals {
    pending: Mutex<Questions>,
    questions: watch::Sender<Vec<ApprovalRequest>>,
}

impl Approvals {
    fn pending(&self) -> MutexGuard<'_, Questions> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<Vec<ApprovalRequest>> {
        self.questions.subscribe()
    }

    fn withdraw(&self, id: &ApprovalId) -> Option<oneshot::Sender<ApprovalDecision>> {
        let mut pending = self.pending();
        let (_, reply) = pending.remove(id)?;
        self.questions
            .send_replace(pending.values().map(|(req, _)| req.clone()).collect());
        Some(reply)
    }

    pub(super) fn answer(
        &self,
        id: &ApprovalId,
        answer: ApprovalAnswer,
    ) -> Result<(), &'static str> {
        let decision = match answer {
            ApprovalAnswer::AllowOnce => ApprovalDecision::AllowOnce,
            ApprovalAnswer::AllowAndRemember { scope } => ApprovalDecision::AllowAndRemember {
                scope: match scope {
                    ClientScope::Session => RememberScope::Session,
                    ClientScope::Project => RememberScope::Project,
                    ClientScope::SharedProject => RememberScope::SharedProject,
                    ClientScope::User => RememberScope::User,
                    _ => return Err("unknown rule scope"),
                },
            },
            ApprovalAnswer::Deny { message } => ApprovalDecision::Deny { message },
            _ => return Err("unknown approval answer"),
        };
        #[expect(
            clippy::map_err_ignore,
            reason = "a send fails only when the request is gone, which the message says, and its error holds the answer"
        )]
        self.withdraw(id)
            .ok_or("approval is no longer pending")?
            .send(decision)
            .map_err(|_| "approval is no longer pending")
    }
}

struct Pending<'a>(&'a Approvals, &'a ApprovalId);

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.0.withdraw(self.1);
    }
}

#[async_trait]
impl Approver for Approvals {
    async fn approve(
        &self,
        request: &ApprovalRequest,
    ) -> Result<ApprovalDecision, ApproverUnavailable> {
        let (reply, rx) = oneshot::channel();
        {
            let mut pending = self.pending();
            pending.insert(request.id.clone(), (request.clone(), reply));
            self.questions
                .send_replace(pending.values().map(|(req, _)| req.clone()).collect());
        }
        let _pending = Pending(self, &request.id);
        #[expect(
            clippy::map_err_ignore,
            reason = "the reply fails only when its sender is gone, which the message says"
        )]
        rx.await
            .map_err(|_| ApproverUnavailable::new("session closed"))
    }
}
