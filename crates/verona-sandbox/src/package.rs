//! Direct, isolated execution of a captured helper (#1591).

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;

use verona_exec::env::StagedHelper;
use verona_exec::process::{PipeError, PipeLimits, PipeOutput, run_piped};

use super::Sandbox;

impl Sandbox {
    /// Run a single captured program through the probed worker. The
    /// helper receives neither the workspace nor any shell, egress,
    /// retry, login or credential grant. Its arguments are literal.
    ///
    /// # Errors
    ///
    /// Reject private staging or setup failures and report interrupted or
    /// incomplete exchanges. Never retry with a weaker profile.
    pub async fn run_packaged(
        &self,
        executable: Arc<[u8]>,
        fixed: &[String],
        request: &[u8],
        limits: PipeLimits,
        cancel: impl Future<Output = ()>,
    ) -> Result<PipeOutput, PipeError> {
        let stage = StagedHelper::prepare(&self.root, executable).await?;
        let (program, file) = stage.executable();
        let (cwd, directory) = stage.working_directory();
        let mut args = vec![
            OsString::from("--verona-nono-v3-package"),
            cwd.as_os_str().to_owned(),
            directory.dev().to_string().into(),
            directory.ino().to_string().into(),
            program.as_os_str().to_owned(),
            file.dev().to_string().into(),
            file.ino().to_string().into(),
        ];
        args.extend(fixed.iter().map(OsString::from));
        let outcome = run_piped(&self.worker, &args, cwd, request, limits, cancel).await;
        // A pre-launch refusal still proves that the program never ran.
        // If both calls failed, keep that earlier, more precise failure.
        let removed = stage.close().await;
        let output = outcome?;
        removed?;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use std::{future::pending, path::Path, time::Duration};

    use super::*;
    use verona_types::ByteSize;

    #[tokio::test]
    #[ignore = "requires the isolated verona-nono worker"]
    #[expect(
        clippy::disallowed_methods,
        reason = "VERONA_TEST_NONO names the sandbox worker for this opt-in test"
    )]
    async fn the_private_executable_and_directory_are_removed_after_completion() {
        let workspace = tempfile::tempdir().unwrap();
        let worker = std::env::var_os("VERONA_TEST_NONO").unwrap();
        let sandbox = Sandbox::new(workspace.path(), Path::new(&worker)).unwrap();
        sandbox.probe().await.unwrap();
        let private = workspace.path().join("secret");
        std::fs::write(&private, "hidden").unwrap();
        let literal = "$(touch forbidden); 'a b'\nnext";
        let args = [
            "isolated".to_owned(),
            private.to_string_lossy().into_owned(),
            literal.to_owned(),
        ];
        let helper: &[u8] = include_bytes!("../../verona-exec/tests/fixtures/packaged.sh");
        let output = sandbox
            .run_packaged(
                Arc::from(helper),
                &args,
                &[],
                PipeLimits {
                    stdout: ByteSize::from_kib(4),
                    stderr: ByteSize::from_kib(4),
                    timeout: Duration::from_secs(10),
                },
                pending(),
            )
            .await
            .unwrap();
        assert!(output.exit.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let (cwd, echoed) = stdout.split_once('\n').unwrap();
        assert_eq!(echoed, literal);
        let cwd = Path::new(cwd);
        assert!(cwd.is_absolute() && !cwd.starts_with(workspace.path()));
        assert!(!cwd.parent().unwrap().try_exists().unwrap());
        assert_eq!(std::fs::read_to_string(&private).unwrap(), "hidden");
    }
}
