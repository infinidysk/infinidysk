//! The connection test (`infinidysk-lab:plans/issue-2236.md` §2): small random objects
//! under `probe/`, never deleted, and how the service treats create-only writes.

use std::future::Future;

use bytes::Bytes;
use object_store::PutMode;
use serde::Serialize;
use tokio::time::Instant;
use utoipa::ToSchema;
use uuid::Uuid;

use super::transport::Put;
use super::{Bucket, Key, Lane, Problem, WriteMode};

/// What the connection test found.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct Probe {
    /// Reads and writes work and a safe write mode exists.
    pub ok: bool,
    /// How the service treats `If-None-Match: *` on `PUT`.
    pub conditional_writes: Conditional,
    /// How repairs would be written; absent when the bucket cannot be used.
    pub write_mode: Option<WriteMode>,
    /// Why the bucket cannot be used.
    pub problem: Option<Problem>,
    /// `problem` as one sentence.
    pub message: Option<String>,
    /// Time for the whole test.
    pub latency_ms: u64,
    pub steps: Vec<Step>,
    /// Objects the test left under `probe/` below the prefix. A lifecycle rule that
    /// expires `probe/` alone removes them.
    pub objects_left: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Conditional {
    /// A second create-only write to the same key was refused and changed nothing.
    Supported,
    /// The service refused create-only writes.
    Rejected,
    /// The service accepted a second create-only write to the same key.
    Ignored,
    /// The test stopped before it could tell.
    Untested,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepName {
    /// Create-only `PUT` of a new object.
    CreateOnly,
    /// Whole `GET` of an object just written, compared with what was sent.
    ReadBack,
    /// Create-only `PUT` of other bytes to the same key.
    RepeatCreate,
    /// Plain `PUT` of a new object, when create-only writes do not work.
    PlainWrite,
    /// `GET` of a key that was never written.
    AbsentRead,
}

#[derive(Clone, Copy, Debug, Serialize, ToSchema)]
pub struct Step {
    pub name: StepName,
    /// The request got the answer the test needs.
    pub ok: bool,
    pub latency_ms: u64,
}

#[derive(Default)]
struct Run {
    steps: Vec<Step>,
    objects: u32,
}

impl Run {
    async fn step<T>(
        &mut self,
        step: StepName,
        request: impl Future<Output = Result<T, Problem>>,
    ) -> Result<T, Problem> {
        let started = Instant::now();
        let result = request.await;
        self.steps.push(Step {
            name: step,
            ok: result.is_ok(),
            latency_ms: millis(started),
        });
        result
    }

    /// Reads `key` back and compares it with `sent`.
    async fn read_back(&mut self, bucket: &Bucket, key: &Key, sent: &Bytes) -> Result<(), Problem> {
        let found = self
            .step(
                StepName::ReadBack,
                bucket.get(Lane::Background, key, sent.len() as u64, None),
            )
            .await;
        match found {
            Ok(Some(found)) if found == *sent => Ok(()),
            Ok(Some(_)) | Err(Problem::TooLarge) => Err(Problem::Mismatch),
            Ok(None) => Err(Problem::Ambiguous),
            Err(problem) => Err(problem),
        }
    }
}

fn millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn random_body() -> Bytes {
    Bytes::from(format!(
        "infinidysk bucket probe\n{}\n",
        Uuid::new_v4().simple()
    ))
}

/// A refusal of the request itself rather than of the account or the connection.
const fn refuses(problem: Problem) -> bool {
    matches!(problem, Problem::Unsupported | Problem::Rejected)
}

impl Bucket {
    /// The connection test. Never downgrades the write mode after an authentication,
    /// connection or service error: those end the test with that problem.
    pub(crate) async fn probe(&self) -> Probe {
        let started = Instant::now();
        let mut run = Run::default();
        let id = Uuid::new_v4().simple();
        let key = |suffix: &str| Key::new(format!("probe/{id}-{suffix}"));
        let (Some(first_key), Some(plain_key), Some(absent_key)) =
            (key("create"), key("plain"), key("absent"))
        else {
            return finish(started, run, Conditional::Untested, Err(Problem::Settings));
        };

        let first = random_body();
        let created = run
            .step(
                StepName::CreateOnly,
                self.put(&first_key, first.clone(), PutMode::Create),
            )
            .await;
        let conditional = match created {
            Ok(Put::Written) => {
                run.objects += 1;
                if let Err(problem) = run.read_back(self, &first_key, &first).await {
                    return finish(started, run, Conditional::Untested, Err(problem));
                }
                let repeated = run
                    .step(
                        StepName::RepeatCreate,
                        self.put(&first_key, random_body(), PutMode::Create),
                    )
                    .await;
                match repeated {
                    Ok(Put::Exists) => match run.read_back(self, &first_key, &first).await {
                        Ok(()) => {
                            let mode = Ok(WriteMode::Conditional);
                            return finish(started, run, Conditional::Supported, mode);
                        }
                        Err(Problem::Mismatch) => Conditional::Ignored,
                        Err(problem) => {
                            return finish(started, run, Conditional::Untested, Err(problem));
                        }
                    },
                    Ok(Put::Written) => Conditional::Ignored,
                    Err(problem) if refuses(problem) => Conditional::Rejected,
                    Err(problem) => {
                        return finish(started, run, Conditional::Untested, Err(problem));
                    }
                }
            }
            // The key is new and random.
            Ok(Put::Exists) => {
                return finish(started, run, Conditional::Untested, Err(Problem::Ambiguous));
            }
            Err(problem) if refuses(problem) => Conditional::Rejected,
            Err(problem) => return finish(started, run, Conditional::Untested, Err(problem)),
        };

        // Without create-only writes: a plain write and a clear miss are needed.
        let plain = random_body();
        let written = run
            .step(
                StepName::PlainWrite,
                self.put(&plain_key, plain.clone(), PutMode::Overwrite),
            )
            .await;
        if let Err(problem) = written {
            return finish(started, run, conditional, Err(problem));
        }
        run.objects += 1;
        if let Err(problem) = run.read_back(self, &plain_key, &plain).await {
            return finish(started, run, conditional, Err(problem));
        }
        let absent = run
            .step(
                StepName::AbsentRead,
                self.get(Lane::Background, &absent_key, 1024, None),
            )
            .await;
        let mode = match absent {
            Ok(None) => Ok(WriteMode::CheckThenWrite),
            Ok(Some(_)) => Err(Problem::Ambiguous),
            Err(Problem::Permission) => Err(Problem::AbsenceUnclear),
            Err(problem) => Err(problem),
        };
        finish(started, run, conditional, mode)
    }
}

fn finish(
    started: Instant,
    run: Run,
    conditional_writes: Conditional,
    mode: Result<WriteMode, Problem>,
) -> Probe {
    let problem = mode.err();
    Probe {
        ok: problem.is_none(),
        conditional_writes,
        write_mode: mode.ok(),
        problem,
        message: problem.map(|p| p.to_string()),
        latency_ms: millis(started),
        steps: run.steps,
        objects_left: run.objects,
    }
}
