//! Speculative Instruct Pro cleanup prepared during pauses in a recording.
//!
//! Drafts never reach the editor until the complete audio has been
//! transcribed and every cleanup input matches.

use std::future::Future;
use std::sync::Arc;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use parking_lot::Mutex;
use tokio::task::AbortHandle;
use whisprgo_core::ContextSnapshot;

use crate::CloudError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftInput {
    pub transcript: String,
    pub context: Option<ContextSnapshot>,
    pub profile_prompt: String,
}

/// Result of [`ProCleanupDraft::resolve`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Polished {
    pub text: String,
    /// The prepared draft request was reused.
    pub reused: bool,
}

type DraftFuture = Shared<BoxFuture<'static, Result<String, CloudError>>>;

struct Draft {
    input: DraftInput,
    result: DraftFuture,
    abort: AbortHandle,
}

/// Holds at most one in-flight speculative cleanup request. A newer draft
/// cancels the older one; identical inputs reuse the existing request.
#[derive(Clone, Default)]
pub struct ProCleanupDraft {
    slot: Arc<Mutex<Option<Draft>>>,
}

impl ProCleanupDraft {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts `polish` for `input` unless the same input is already in flight
    /// or finished successfully. Spawns on the shared runtime.
    pub fn start<F, Fut>(&self, input: DraftInput, polish: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<String, CloudError>> + Send + 'static,
    {
        if input.transcript.is_empty() {
            return;
        }
        let mut slot = self.slot.lock();
        if let Some(draft) = slot.as_ref()
            && draft.input == input
            && !matches!(draft.result.peek(), Some(Err(_)))
        {
            return;
        }
        if let Some(previous) = slot.take() {
            previous.abort.abort();
        }
        let task = whisprgo_core::rt::spawn(async move { polish().await });
        let abort = task.abort_handle();
        let result = async move { task.await.unwrap_or(Err(CloudError::Cancelled)) }
            .boxed()
            .shared();
        *slot = Some(Draft {
            input,
            result,
            abort,
        });
    }

    /// Reuses the prepared request only on an exact input match (awaiting it
    /// if still running); otherwise (or if the draft failed) runs `polish`.
    ///
    /// Dropping the returned future while it awaits the draft cancels the
    /// draft's request too, so a cancelled dictation never retries cleanup.
    pub async fn resolve<F, Fut>(
        &self,
        input: DraftInput,
        polish: F,
    ) -> Result<Polished, CloudError>
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = Result<String, CloudError>> + Send,
    {
        let prepared = {
            let slot = self.slot.lock();
            slot.as_ref()
                .filter(|draft| draft.input == input)
                .map(|draft| (draft.result.clone(), draft.abort.clone()))
        };
        if let Some((result, abort)) = prepared {
            let guard = AbortOnDrop(Some(abort));
            let outcome = result.await;
            guard.disarm();
            if let Ok(text) = outcome {
                return Ok(Polished { text, reused: true });
            }
            // A failed speculative call must not suppress the normal final
            // attempt. Cancellation of the dictation (dropping this future)
            // still wins.
        }
        self.cancel();
        let text = polish().await?;
        Ok(Polished {
            text,
            reused: false,
        })
    }

    pub fn cancel(&self) {
        if let Some(draft) = self.slot.lock().take() {
            draft.abort.abort();
        }
    }
}

struct AbortOnDrop(Option<AbortHandle>);

impl AbortOnDrop {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(abort) = self.0.take() {
            abort.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::sync::Notify;
    use whisprgo_core::ContextSnapshot;

    use super::{DraftInput, ProCleanupDraft};
    use crate::CloudError;
    use crate::test_support::block_on;

    fn input(transcript: &str, context: Option<ContextSnapshot>, profile: &str) -> DraftInput {
        DraftInput {
            transcript: transcript.into(),
            context,
            profile_prompt: profile.into(),
        }
    }

    fn default_input() -> DraftInput {
        input("um Tuesday", None, "")
    }

    /// Signals `started`, then waits until cancelled (signalling `cancelled`).
    fn hanging(
        started: Arc<Notify>,
        cancelled: Arc<Notify>,
    ) -> impl Future<Output = Result<String, CloudError>> {
        struct OnDrop(Arc<Notify>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }
        async move {
            let _signal = OnDrop(cancelled);
            started.notify_one();
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok("unexpected".to_string())
        }
    }

    #[test]
    fn matching_draft_reuses_one_cleanup_request() {
        block_on(async {
            let draft = ProCleanupDraft::new();
            let calls = Arc::new(AtomicUsize::new(0));
            let counted = calls.clone();
            draft.start(default_input(), move || async move {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok("Tuesday.".to_string())
            });
            // Duplicate previews during the same pause must not send again.
            draft.start(default_input(), || async {
                panic!("Duplicate draft requested cleanup")
            });
            let result = draft
                .resolve(default_input(), || async {
                    panic!("Matching final transcript requested cleanup again")
                })
                .await
                .unwrap();
            assert_eq!(result.text, "Tuesday.");
            assert!(result.reused);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn changed_transcript_profile_or_context_rejects_draft() {
        let context = ContextSnapshot {
            application_name: "Editor".into(),
            text_before_cursor: "Meeting: ".into(),
            ..Default::default()
        };
        for final_input in [
            input("Tuesday no actually Wednesday", None, ""),
            input("um Tuesday", None, "Use bullet points"),
            input("um Tuesday", Some(context.clone()), ""),
        ] {
            block_on(async {
                let draft = ProCleanupDraft::new();
                draft.start(default_input(), || async { Ok("Tuesday.".to_string()) });
                let result = draft
                    .resolve(final_input, || async { Ok("fresh final text".to_string()) })
                    .await
                    .unwrap();
                assert!(!result.reused);
                assert_eq!(result.text, "fresh final text");
            });
        }
    }

    #[test]
    fn failed_draft_gets_normal_final_attempt() {
        block_on(async {
            let draft = ProCleanupDraft::new();
            draft.start(default_input(), || async { Err(CloudError::Unreachable) });
            let result = draft
                .resolve(default_input(), || async { Ok("Tuesday.".to_string()) })
                .await
                .unwrap();
            assert!(!result.reused);
            assert_eq!(result.text, "Tuesday.");
        });
    }

    #[test]
    fn final_failure_is_not_hidden_by_draft() {
        block_on(async {
            let draft = ProCleanupDraft::new();
            draft.start(default_input(), || async { Err(CloudError::Unreachable) });
            let result = draft
                .resolve(default_input(), || async {
                    Err(CloudError::Service {
                        status: 500,
                        message: "final".into(),
                    })
                })
                .await;
            assert_eq!(
                result,
                Err(CloudError::Service {
                    status: 500,
                    message: "final".into()
                })
            );
        });
    }

    #[test]
    fn failed_draft_can_be_started_again_for_the_same_input() {
        block_on(async {
            let draft = ProCleanupDraft::new();
            draft.start(default_input(), || async { Err(CloudError::Unreachable) });
            tokio::time::sleep(Duration::from_millis(50)).await;
            // Wait for the failure to be observed through the shared future.
            let failed = draft.slot.lock().as_ref().unwrap().result.clone();
            assert!(failed.await.is_err());
            draft.start(default_input(), || async { Ok("Tuesday.".to_string()) });
            let result = draft
                .resolve(default_input(), || async {
                    panic!("draft should be reused")
                })
                .await
                .unwrap();
            assert_eq!(
                result,
                super::Polished {
                    text: "Tuesday.".into(),
                    reused: true
                }
            );
        });
    }

    #[test]
    fn empty_transcript_starts_nothing() {
        block_on(async {
            let draft = ProCleanupDraft::new();
            draft.start(input("", None, ""), || async {
                panic!("empty transcript drafted")
            });
            assert!(draft.slot.lock().is_none());
        });
    }

    #[test]
    fn cancelled_recording_cannot_reuse_its_draft() {
        block_on(async {
            let draft = ProCleanupDraft::new();
            draft.start(default_input(), || async { Ok("stale".to_string()) });
            draft.cancel();
            let result = draft
                .resolve(default_input(), || async {
                    Ok("new recording".to_string())
                })
                .await
                .unwrap();
            assert!(!result.reused);
            assert_eq!(result.text, "new recording");
        });
    }

    #[test]
    fn cancelling_final_wait_cancels_speculative_request_without_retry() {
        block_on(async {
            let draft = ProCleanupDraft::new();
            let (started, cancelled) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
            let (s, c) = (started.clone(), cancelled.clone());
            draft.start(default_input(), move || hanging(s, c));
            tokio::time::timeout(Duration::from_secs(2), started.notified())
                .await
                .expect("draft started");

            let resolving = draft.clone();
            let final_wait = tokio::spawn(async move {
                resolving
                    .resolve(default_input(), || async {
                        panic!("Cancelled dictation must not retry cleanup")
                    })
                    .await
            });
            tokio::time::sleep(Duration::from_millis(50)).await;
            final_wait.abort();
            assert!(final_wait.await.unwrap_err().is_cancelled());
            tokio::time::timeout(Duration::from_secs(2), cancelled.notified())
                .await
                .expect("speculative cleanup cancelled");
            // Also covers cancellation before resolve begins running.
            draft.cancel();
        });
    }

    #[test]
    fn replacing_draft_cancels_old_cleanup() {
        block_on(async {
            let draft = ProCleanupDraft::new();
            let (started, cancelled) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
            let (s, c) = (started.clone(), cancelled.clone());
            draft.start(default_input(), move || hanging(s, c));
            tokio::time::timeout(Duration::from_secs(2), started.notified())
                .await
                .expect("old draft started");

            let revised = input("Wednesday", None, "");
            draft.start(revised.clone(), || async { Ok("Wednesday.".to_string()) });
            let result = draft
                .resolve(revised, || async { Ok("unexpected".to_string()) })
                .await
                .unwrap();
            assert_eq!(result.text, "Wednesday.");
            assert!(result.reused);
            tokio::time::timeout(Duration::from_secs(2), cancelled.notified())
                .await
                .expect("old draft cancelled");
        });
    }
}
