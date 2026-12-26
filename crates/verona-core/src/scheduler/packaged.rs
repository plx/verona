//! The host callback for a supervised, frozen executable (#1591).
//!
//! Register it through the ordinary native tool registry. Only the scheduler
//! selects a mode, runs hooks and authorizes an operation. A helper gets one
//! exchange with the final arguments, no workspace grant and no retry path.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use verona_exec::process::{PipeError, PipeLimits, PipeOutput};
use verona_model::id::ObjectRef;
use verona_sandbox::Sandbox;
use verona_tools::context::ToolContext;
use verona_tools::exchange::{DOCUMENT_LIMIT, Exchange, ExchangeError, Response};
use verona_tools::result::{EffectCertainty, ExecutionStatus, ToolError, ToolResult};
use verona_tools::tool::{NativeMode, NativeTool};
use verona_types::error::ErrorChain;
use verona_types::resource::ResourceLabel;
use verona_types::{Blake3Digest, ByteSize};

use crate::prepare::packages::{FreezeError, FrozenPackages, PackageImplementation};

/// A host cannot bind the requested executable to an isolated runner.
#[derive(Debug, thiserror::Error)]
pub enum PackageLaunchError {
    /// The selected inventory could not be identified.
    #[error(transparent)]
    Capture(#[from] FreezeError),
    /// No selected implementation or declared executable bytes.
    #[error("a captured executable asset is required")]
    Executable,
    /// The selected package does not have a frozen revision.
    #[error("the packaged tool has no frozen revision")]
    Revision,
    /// The host cannot run the selected operating system or CPU target.
    #[error("the packaged tool does not support this platform")]
    Platform,
    /// The offered runtime differs from the frozen runtime.
    #[error("the packaged tool requires a different runtime")]
    Runtime,
    /// No applicable sandbox or deadline was offered.
    #[error("the packaged tool requires an OS sandbox and a finite deadline")]
    Isolation,
    /// The worker could not install the selected policy.
    #[error("the packaged tool sandbox is unavailable ({0})")]
    Probe(std::io::ErrorKind),
}

/// An embedding host's binding of a registered tool family to one checked
/// executable. The selected asset is retained independently of live files.
pub struct PackagedTool {
    package_index_ref: ObjectRef,
    label: ResourceLabel,
    revision: Blake3Digest,
    image: Arc<[u8]>,
    fixed: Vec<String>,
    sandbox: Sandbox,
    limits: PipeLimits,
}

impl fmt::Debug for PackagedTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackagedTool")
            .field("revision", &self.revision)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl PackagedTool {
    /// Select an implementation from the same frozen set as the modes.
    /// `runtime` identifies the runtime that the host actually provides.
    /// Probe isolation before making the callback available to the registry.
    ///
    /// # Errors
    ///
    /// Reject missing bytes or identity, unsupported platforms, a mismatched
    /// runtime, disabled or unavailable isolation or an unusable deadline.
    pub async fn bind(
        packages: &FrozenPackages,
        label: &ResourceLabel,
        runtime: Blake3Digest,
        sandbox: Option<&Sandbox>,
        timeout: Duration,
    ) -> Result<Self, PackageLaunchError> {
        let revision = packages
            .revision(&label.package)
            .ok_or(PackageLaunchError::Revision)?;
        let Some(PackageImplementation::Executable {
            file,
            arguments,
            platform,
            architecture,
            runtime: pinned,
        }) = packages.implementation(label)
        else {
            return Err(PackageLaunchError::Executable);
        };
        if !cfg!(any(target_os = "linux", target_os = "macos"))
            || platform.as_str() != std::env::consts::OS
            || architecture.as_str() != std::env::consts::ARCH
        {
            return Err(PackageLaunchError::Platform);
        }
        if *pinned != runtime {
            return Err(PackageLaunchError::Runtime);
        }
        let bytes = packages
            .prepared()
            .inventory()
            .packages()
            .get(&label.package)
            .and_then(|package| package.asset(file))
            .filter(|bytes| !bytes.is_empty())
            .ok_or(PackageLaunchError::Executable)?;
        let sandbox = sandbox
            .filter(|_| !timeout.is_zero())
            .ok_or(PackageLaunchError::Isolation)?;
        // Probe failures may name the private worker path. Only the kind
        // crosses into registration diagnostics.
        sandbox
            .probe()
            .await
            .map_err(|error| PackageLaunchError::Probe(error.kind()))?;
        Ok(Self {
            package_index_ref: packages.index_ref()?,
            label: label.clone(),
            revision,
            image: Arc::from(bytes),
            fixed: arguments.clone(),
            sandbox: sandbox.clone(),
            limits: PipeLimits {
                stdout: DOCUMENT_LIMIT,
                stderr: ByteSize::from_kib(64),
                timeout,
            },
        })
    }
}

#[async_trait]
impl NativeTool for PackagedTool {
    async fn call(
        &self,
        mode: &NativeMode,
        context: &ToolContext,
        arguments: Value,
    ) -> Result<ToolResult, ToolError> {
        if mode.package_index_ref() != self.package_index_ref
            || mode.label() != &self.label
            || mode.revision() != self.revision
        {
            return Ok(rejected("the executable does not match this tool revision"));
        }
        if context.is_cancelled() {
            return Ok(cancelled_before_launch());
        }
        let exchange = match Exchange::new(
            context.operation_id(),
            mode.mode(),
            mode.input(),
            mode.success(),
            mode.manual().map(|manual| &manual.label),
            &arguments,
        ) {
            Ok(exchange) => exchange,
            Err(error) => return Ok(rejected(ErrorChain::new(&error).to_string())),
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let output = self
            .sandbox
            .run_packaged(
                Arc::clone(&self.image),
                &self.fixed,
                exchange.request(),
                self.limits,
                context.cancellation().cancelled(),
            )
            .await;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let output = Err(PipeError::Refused);
        Ok(disposition(exchange, output))
    }
}

fn rejected(reason: impl Into<String>) -> ToolResult {
    ToolResult::error(reason).with_execution(ExecutionStatus::Rejected, EffectCertainty::NotStarted)
}

fn cancelled_before_launch() -> ToolResult {
    ToolResult::error(PipeError::CancelledBeforeLaunch.to_string())
        .with_execution(ExecutionStatus::Interrupted, EffectCertainty::NotStarted)
}

pub(super) fn disposition(
    exchange: Exchange<'_>,
    output: Result<PipeOutput, PipeError>,
) -> ToolResult {
    let output = match output {
        Ok(output) => output,
        Err(PipeError::Refused) => {
            return rejected("the packaged operation was refused before launch");
        }
        Err(PipeError::CancelledBeforeLaunch) => return cancelled_before_launch(),
        Err(error) if !error.started() => {
            return ToolResult::error(error.to_string())
                .with_execution(ExecutionStatus::LaunchFailure, EffectCertainty::NotStarted);
        }
        Err(error) => {
            return ToolResult::error(error.to_string())
                .with_execution(ExecutionStatus::Interrupted, EffectCertainty::Unknown);
        }
    };
    // No stderr, executable path or fixed command arguments enter tool
    // results. A child cannot confer authority by returning a path.
    let (result, status) = match exchange.finish(output.exit, &output.stdout) {
        Ok(Response::Success(value)) => (
            ToolResult::new(Vec::new()).with_structured(value),
            ExecutionStatus::Success,
        ),
        Ok(Response::Domain(problem)) => (
            ToolResult::error(format!(
                "Untrusted helper error [{}]\n{}",
                problem.code(),
                problem.message()
            )),
            ExecutionStatus::DomainFailure,
        ),
        Err(error) => {
            let status = match error {
                ExchangeError::Execution => ExecutionStatus::ExecutionFailure,
                ExchangeError::Output(_) => ExecutionStatus::OutputContractFailure,
                ExchangeError::Document(_)
                | ExchangeError::Envelope
                | ExchangeError::Version
                | ExchangeError::Call
                | ExchangeError::Domain => ExecutionStatus::ProtocolFailure,
            };
            (
                ToolResult::error(ErrorChain::new(&error).to_string()),
                status,
            )
        }
    };
    result.with_execution(status, EffectCertainty::Unknown)
}
