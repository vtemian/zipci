use super::{Client, Duration, Instant, display_detail, print_json};
use crate::github::Phase;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

// The final snapshot has already been printed. Keep CI outcomes separate from
// command failures so callers can distinguish all three without parsing stderr.
#[derive(Debug)]
pub enum WaitExit {
    Unsuccessful,
    Timeout,
}

impl WaitExit {
    pub fn code(&self) -> i32 {
        match self {
            Self::Unsuccessful => 2,
            Self::Timeout => 124,
        }
    }
}

impl std::fmt::Display for WaitExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unsuccessful => "run finished without success",
            Self::Timeout => "wait timed out, check run status",
        })
    }
}

impl std::error::Error for WaitExit {}

pub(super) fn run(mut client: Client, id: u64, seconds: u64, structured: bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    client.deadline = Some(deadline);
    let mut last: Option<Value> = None;
    while Instant::now() < deadline {
        let run = match client.request(&format!("/{id}"), None) {
            Err(error) if error.is::<WaitExit>() => break,
            result => result?,
        };
        ensure!(run["id"] == id, "unexpected run ID");
        let phase: Phase = serde_json::from_value(run["phase"].clone()).context("invalid phase")?;
        if !phase.active() {
            display_detail(&run, structured)?;
            return if phase == Phase::Success {
                Ok(())
            } else {
                Err(WaitExit::Unsuccessful.into())
            };
        }
        last = Some(run);
        std::thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(1)),
        );
    }
    if let Some(mut run) = last {
        run["timed_out"] = true.into();
        display_detail(&run, structured)?;
    } else if structured {
        print_json(
            &json!({"id":id, "timed_out":true, "ok":false, "error":"wait timed out before the first status"}),
        )?;
    }
    Err(WaitExit::Timeout.into())
}
