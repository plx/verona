//! Opt-in prompt quality reports and offline fixture checks (#297).

mod decisions;
mod fixture;
mod headless;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{env, fs::OpenOptions, io::Write, path::Path};

use anyhow::{Context, Result, bail, ensure};
use serde_json::json;

fn live_config(setting: impl Fn(&str) -> Option<String>) -> Result<headless::Provider> {
    let model = setting("VERONA_REGRESSION_MODEL")
        .filter(|m| !m.trim().is_empty())
        .context("select an Anthropic model with VERONA_REGRESSION_MODEL")?;
    let per_task_microusd = setting("VERONA_REGRESSION_TASK_MICROUSD")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .context("set a positive VERONA_REGRESSION_TASK_MICROUSD budget")?;
    let key = setting("ANTHROPIC_API_KEY")
        .filter(|v| !v.trim().is_empty())
        .context("missing ANTHROPIC_API_KEY")?;
    Ok(headless::Provider::Anthropic {
        model,
        key: key.into(),
        per_task_microusd,
    })
}

#[test]
fn live_settings_require_an_explicit_model_budget_and_key() {
    for missing in [
        "VERONA_REGRESSION_MODEL",
        "VERONA_REGRESSION_TASK_MICROUSD",
        "ANTHROPIC_API_KEY",
    ] {
        assert!(live_config(|key| (key != missing).then(|| "1".to_owned())).is_err());
    }
    for invalid in ["0", "-1", "1.5", ""] {
        assert!(
            live_config(|key| Some(
                if key.ends_with("MICROUSD") {
                    invalid
                } else {
                    "fixture"
                }
                .to_owned()
            ))
            .is_err()
        );
    }
}

// This is the only entry point that accepts any live settings. A routine
// test run never consults credentials, even when they are set on the host.
#[tokio::test]
#[ignore = "manual only, see docs/testing/prompt-regressions.md"]
async fn write_report() -> Result<()> {
    let Some(path) = env::var_os("VERONA_REGRESSION_REPORT") else {
        return Ok(());
    };
    let live = match env::var("VERONA_REGRESSION_PROVIDER").as_deref() {
        Err(env::VarError::NotPresent) | Ok("fixture") => None,
        Ok("anthropic") => Some(live_config(|key| env::var(key).ok())?),
        _ => bail!("choose fixture or anthropic with VERONA_REGRESSION_PROVIDER"),
    };
    let revision = env::var("VERONA_REGRESSION_REVISION").ok();
    ensure!(
        live.is_none() || revision.as_deref().is_some_and(|v| !v.trim().is_empty()),
        "identify the candidate with VERONA_REGRESSION_REVISION"
    );
    let decisions = if let Some(dir) = env::var_os("VERONA_REGRESSION_REPLAY") {
        decisions::replay(Path::new(&dir))?
    } else {
        decisions::scripted()?
    };
    // Reserve a new report before spending any tokens.
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.write(true).create_new(true).open(path)?;
    let headless = if let Some(provider) = live {
        headless::run(&provider).await?
    } else {
        headless::offline().await?
    };
    let report = json!({
        "version":"prompt-regressions-v1", "revision":revision,
        "headless":headless, "decisions":decisions
    });
    file.write_all(&serde_json::to_vec_pretty(&report)?)?;
    file.sync_all()?;
    println!("Headless score {}", headless["score"]);
    Ok(())
}
