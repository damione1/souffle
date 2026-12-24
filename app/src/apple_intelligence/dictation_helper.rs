//! The helper process dictations share.
//!
//! Someone is waiting for the text, so the process starts while they are still
//! speaking, stays for the next dictation, and stops once nobody dictates.
//! Meeting summaries keep their own disposable processes: a summary that runs
//! for a minute, or crashes, never holds a dictation back.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use tokio::sync::oneshot;

use super::{
    AppleIntelligenceError, ChildReaper, GenerationRequest, HelperRequest, helper_command,
    read_helper_response, spawn_helper_with_deadline,
};

/// Longer than nearly every dictation, so the process started with one is
/// still there when it ends.
const IDLE_LIMIT: Duration = Duration::from_secs(5 * 60);

/// Nobody waits for a process started ahead, but a start that hangs must not
/// hold up the dictation behind it for good.
const PREWARM_START_LIMIT: Duration = Duration::from_secs(5);

enum Job {
    Prewarm {
        system_prompt: String,
    },
    Generate {
        request: GenerationRequest,
        deadline: Instant,
        reply: oneshot::Sender<Result<String, AppleIntelligenceError>>,
    },
}

pub(crate) struct DictationHelper {
    jobs: Sender<Job>,
}

impl DictationHelper {
    pub(crate) fn shared() -> &'static Self {
        static SHARED: OnceLock<DictationHelper> = OnceLock::new();
        SHARED.get_or_init(|| Self::new(helper_command, IDLE_LIMIT))
    }

    /// Starts the thread that owns the process. The process itself waits for
    /// the first job.
    fn new(
        command: impl FnMut() -> Result<Command, AppleIntelligenceError> + Send + 'static,
        idle_limit: Duration,
    ) -> Self {
        let (jobs, inbox) = unbounded();
        let supervisor = Supervisor {
            command,
            idle_limit,
            helper: None,
        };
        if let Err(error) = std::thread::Builder::new()
            .name("apple-ai-helper".into())
            .spawn(move || supervisor.run(&inbox))
        {
            tracing::error!(error = %error, "Apple Intelligence helper thread did not start");
        }
        Self { jobs }
    }

    /// Start the process and load the model for a dictation that will be
    /// rewritten with `system_prompt`. Returns at once.
    pub(crate) fn prewarm(&self, system_prompt: String) {
        // Without its thread, the rewrite itself reports the failure.
        let _ = self.jobs.send(Job::Prewarm { system_prompt });
    }

    /// One attempt, answered by `deadline` whatever the process does.
    pub(crate) async fn generate(
        &self,
        request: GenerationRequest,
        deadline: Instant,
    ) -> Result<String, AppleIntelligenceError> {
        let (reply, answer) = oneshot::channel();
        let _ = self.jobs.send(Job::Generate {
            request,
            deadline,
            reply,
        });
        answer.await.unwrap_or_else(|_| {
            Err(AppleIntelligenceError::ProcessFailure(
                "helper thread is not running".into(),
            ))
        })
    }
}

struct Supervisor<C> {
    command: C,
    idle_limit: Duration,
    /// Only a process that answered, or was just started, comes back here.
    /// Dropping one kills and reaps it.
    helper: Option<LiveHelper>,
}

impl<C: FnMut() -> Result<Command, AppleIntelligenceError>> Supervisor<C> {
    fn run(mut self, inbox: &Receiver<Job>) {
        loop {
            let job = match self.helper {
                Some(_) => inbox.recv_timeout(self.idle_limit),
                None => inbox.recv().map_err(RecvTimeoutError::from),
            };
            match job {
                Ok(Job::Prewarm { system_prompt }) => {
                    if let Err(error) = self.prewarm(system_prompt) {
                        tracing::warn!(error = %error, "Apple Intelligence helper was not started ahead");
                    }
                }
                Ok(Job::Generate {
                    request,
                    deadline,
                    reply,
                }) => {
                    let _ = reply.send(self.generate(request, deadline));
                }
                Err(RecvTimeoutError::Timeout) => self.helper = None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn prewarm(&mut self, system_prompt: String) -> Result<(), AppleIntelligenceError> {
        let request = HelperRequest::Prewarm { system_prompt }.encode()?;
        let helper = self.running_helper(Instant::now() + PREWARM_START_LIMIT)?;
        helper.send(request);
        self.helper = Some(helper);
        Ok(())
    }

    fn generate(
        &mut self,
        request: GenerationRequest,
        deadline: Instant,
    ) -> Result<String, AppleIntelligenceError> {
        let out_of_time = || AppleIntelligenceError::Timeout("rewrite budget spent".into());
        if Instant::now() >= deadline {
            return Err(out_of_time());
        }
        let request = HelperRequest::Generate(request).encode()?;
        let helper = self.running_helper(deadline)?;
        helper.send(request);
        match helper.answers.recv_deadline(deadline) {
            Ok(answer) => {
                self.helper = Some(helper);
                answer
            }
            Err(RecvTimeoutError::Timeout) => Err(out_of_time()),
            Err(RecvTimeoutError::Disconnected) => {
                Err(AppleIntelligenceError::ProcessFailure(helper.end()))
            }
        }
    }

    fn running_helper(&mut self, deadline: Instant) -> Result<LiveHelper, AppleIntelligenceError> {
        if let Some(mut helper) = self.helper.take()
            && helper.is_running()
        {
            return Ok(helper);
        }
        LiveHelper::start((self.command)()?, deadline)
    }
}

struct LiveHelper {
    process: ChildReaper,
    requests: Sender<Vec<u8>>,
    answers: Receiver<Result<String, AppleIntelligenceError>>,
}

impl LiveHelper {
    fn start(mut command: Command, deadline: Instant) -> Result<Self, AppleIntelligenceError> {
        // What a crashing process prints could quote the dictation.
        command.stderr(Stdio::null());
        let mut process = ChildReaper(Some(spawn_helper_with_deadline(command, deadline)?));
        let mut stdin = process
            .child_mut()
            .stdin
            .take()
            .ok_or("Apple Intelligence helper stdin unavailable")?;
        let mut stdout = process
            .child_mut()
            .stdout
            .take()
            .ok_or("Apple Intelligence helper stdout unavailable")?;

        // Both ends of the pipes can block for as long as the process likes.
        let (requests, to_write) = unbounded::<Vec<u8>>();
        let (answered, answers) = unbounded();
        let threads = std::thread::Builder::new()
            .name("apple-ai-requests".into())
            .spawn(move || {
                while let Ok(request) = to_write.recv()
                    && stdin.write_all(&request).is_ok()
                {}
            })
            .and_then(|_| {
                std::thread::Builder::new()
                    .name("apple-ai-answers".into())
                    .spawn(move || {
                        while let Ok(answer) = read_helper_response(&mut stdout)
                            && answered.send(answer).is_ok()
                        {}
                    })
            });
        if let Err(error) = threads {
            return Err(AppleIntelligenceError::ProcessFailure(format!(
                "start helper pipes: {error}"
            )));
        }
        Ok(Self {
            process,
            requests,
            answers,
        })
    }

    fn is_running(&mut self) -> bool {
        matches!(self.process.child_mut().try_wait(), Ok(None))
    }

    /// A process that is gone shows on `answers`.
    fn send(&self, request: Vec<u8>) {
        let _ = self.requests.send(request);
    }

    fn end(mut self) -> String {
        match self.process.kill_and_reap() {
            Some(status) => format!("helper ended before answering ({status})"),
            None => "helper ended before answering".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::apple_intelligence::{APPLE_AI_BRIDGE_HEALTHY, encode_helper_response};

    fn request() -> GenerationRequest {
        GenerationRequest {
            system_prompt: "instructions".into(),
            user_content: "on se voit mardi".into(),
            temperature: 0.0,
            max_tokens: 96,
        }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    /// A stand-in process that notes its pid, then answers every request.
    fn answering(pids: &Path) -> Command {
        let request = HelperRequest::Generate(request()).encode().unwrap();
        let answer: String = encode_helper_response(Ok("On se voit mardi.".into()))
            .unwrap()
            .iter()
            .map(|byte| format!("\\{byte:03o}"))
            .collect();
        script(
            &format!(
                "while [ $(dd bs=1 count={size} 2>/dev/null | wc -c) -eq {size} ]; do printf '{answer}'; done",
                size = request.len()
            ),
            pids,
        )
    }

    fn script(body: &str, pids: &Path) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &format!("echo $$ >> \"$1\"; {body}"), "helper"])
            .arg(pids);
        command
    }

    fn started(pids: &Path) -> Vec<libc::pid_t> {
        std::fs::read_to_string(pids)
            .unwrap_or_default()
            .lines()
            .map(|pid| pid.parse().unwrap())
            .collect()
    }

    /// Gone and reaped: a zombie still answers signal 0.
    fn is_gone(pid: libc::pid_t) -> bool {
        unsafe { libc::kill(pid, 0) == -1 }
    }

    #[tokio::test]
    async fn dictations_in_a_row_share_a_process_that_stops_once_idle() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let for_command = pids.clone();
        let helper = DictationHelper::new(
            move || Ok(answering(&for_command)),
            Duration::from_millis(400),
        );
        assert!(
            started(&pids).is_empty(),
            "a process started before any dictation"
        );

        for _ in 0..3 {
            assert_eq!(
                helper.generate(request(), soon()).await.as_deref(),
                Ok("On se voit mardi.")
            );
        }
        let processes = started(&pids);
        assert_eq!(processes.len(), 1, "one process for the three dictations");

        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(is_gone(processes[0]), "the idle process was not stopped");
        assert!(helper.generate(request(), soon()).await.is_ok());
        assert_eq!(started(&pids).len(), 2);
    }

    /// SOU-336 AC1, AC2: a late, a crashed and an ended process each cost one
    /// rewrite, and the next dictation gets a new process.
    #[tokio::test]
    async fn a_process_that_fails_a_dictation_is_replaced_for_the_next() {
        for (body, timed_out) in [
            ("exec sleep 5", true),
            ("dd bs=1 count=1 >/dev/null 2>&1; kill -ABRT $$", false),
            ("exit 1", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let pids = dir.path().join("pids");
            let starts = Arc::new(AtomicUsize::new(0));
            let (for_command, counted) = (pids.clone(), Arc::clone(&starts));
            let helper = DictationHelper::new(
                move || {
                    Ok(match counted.fetch_add(1, Ordering::SeqCst) {
                        0 => script(body, &for_command),
                        _ => answering(&for_command),
                    })
                },
                Duration::from_secs(60),
            );

            let asked = Instant::now();
            let error = helper
                .generate(request(), Instant::now() + Duration::from_millis(500))
                .await
                .unwrap_err();
            assert!(asked.elapsed() < Duration::from_secs(2), "{body}");
            assert_eq!(
                matches!(error, AppleIntelligenceError::Timeout(_)),
                timed_out,
                "{body}: {error}"
            );

            assert!(helper.generate(request(), soon()).await.is_ok(), "{body}");
            let processes = started(&pids);
            assert_eq!(processes.len(), 2, "{body}");
            assert!(is_gone(processes[0]), "{body}");
            assert!(APPLE_AI_BRIDGE_HEALTHY.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn a_process_that_died_between_two_dictations_costs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let for_command = pids.clone();
        let helper =
            DictationHelper::new(move || Ok(answering(&for_command)), Duration::from_secs(60));
        assert!(helper.generate(request(), soon()).await.is_ok());
        unsafe { libc::kill(started(&pids)[0], libc::SIGKILL) };
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(helper.generate(request(), soon()).await.is_ok());
        assert_eq!(started(&pids).len(), 2);
    }
}
