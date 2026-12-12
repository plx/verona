"""Install and run Verona in a Harbor Linux task environment (#299)."""

import json
import os
import secrets
import shlex
import shutil
import stat
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Literal

from harbor.agents.installed.base import BaseInstalledAgent
from harbor.agents.options import InstalledAgentOptions
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext


class VeronaOptions(InstalledAgentOptions):
    """Require an explicit executable and preserve Verona's normal default."""

    binary: str
    permission_mode: Literal["default", "accept-edits", "plan", "bypass"] = "default"


class Verona(BaseInstalledAgent):
    """Upload a local Linux executable and preserve each trial's journal."""

    options_model = VeronaOptions

    @staticmethod
    def name() -> str:
        return "verona"

    def __init__(self, logs_dir: Path, **kwargs):
        super().__init__(logs_dir, **kwargs)
        if self.options.skip_install:
            raise ValueError("Verona requires installation from the selected binary")
        self.binary = Path(self.options.binary).resolve(strict=True)
        if not self.binary.is_file():
            raise ValueError("binary must name a Verona Linux executable")
        # Restrict the main role to the provider named by Harbor.
        provider, _, model = (self.model_name or "").partition("/")
        if provider not in {"anthropic", "openai"} or not model or "/" in model:
            raise ValueError("expected --model anthropic/<id> or openai/<id>")
        self.model = model
        self.provider = provider
        allowed = {f"{provider.upper()}_API_KEY", f"{provider.upper()}_BASE_URL"}
        self.provider_env = {
            key: value for key, value in self.extra_env.items() if key in allowed
        }
        self.stage = f"/tmp/verona-{secrets.token_hex(16)}"
        self.executable = f"{self.stage}/verona"

    async def install(self, environment: BaseEnvironment) -> None:
        """Use a per-trial directory outside the task's working tree."""
        result = await environment.exec(command=f"mkdir -m 700 {self.stage}")
        if result.return_code:
            raise RuntimeError("Verona could not create a trial directory")
        await environment.upload_file(self.binary, self.executable)
        # Docker uploads may be root-owned even when the agent is unprivileged.
        result = await environment.exec(
            command=f"chmod 755 {self.executable}", user="root"
        )
        if result.return_code:
            raise RuntimeError("Verona installation failed")
        version = await environment.exec(command=f"{self.executable} --version")
        if version.return_code or not (version.stdout or "").startswith("verona "):
            raise RuntimeError("Check the Verona Linux binary and task architecture")
        self._version = version.stdout.strip().removeprefix("verona ")
        if self.options.version and self.options.version != self.version():
            raise RuntimeError("Uploaded Verona binary has an unexpected version")

    async def _collect(
        self, environment: BaseEnvironment, home: str, name: str
    ) -> None:
        """Keep the journal, object store and catalog together, without extraction."""
        archive = f"{self.stage}/{name}"
        result = await environment.exec(
            command=f"tar -cf {archive} -C {home} data/projects"
        )
        if result.return_code:
            raise RuntimeError("Verona produced no readable project journal")
        self.logs_dir.mkdir(parents=True, exist_ok=True)
        with TemporaryDirectory() as tmp:
            source = Path(tmp) / name
            await environment.download_file(archive, source)
            if not stat.S_ISREG(source.lstat().st_mode):
                raise RuntimeError("Expected a regular Verona journal archive")
            with source.open("rb") as data, (self.logs_dir / name).open("xb") as target:
                os.fchmod(target.fileno(), 0o600)
                shutil.copyfileobj(data, target)

    async def _report(
        self,
        environment: BaseEnvironment,
        home: str,
        context: AgentContext,
    ) -> None:
        # The home is unique to this trial. Include any detached children.
        usage = await environment.exec(
            command=f"{self.executable} usage --all --json",
            env={"VERONA_HOME": home},
        )
        if usage.return_code:
            raise RuntimeError("Could not report Verona usage")
        totals = json.loads(usage.stdout)["total"]
        context.n_cache_tokens = totals["cache_read_tokens"]
        context.n_input_tokens = (
            totals["input_tokens"]
            + totals["cache_read_tokens"]
            + totals["cache_write_tokens"]
        )
        context.n_output_tokens = totals["output_tokens"]
        context.cost_usd = totals["cost_usd"]

    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        """Drive the headless CLI via stdin and report its observed token counts."""
        run_id = secrets.token_hex(8)
        prompt = f"{self.stage}/prompt-{run_id}"
        with TemporaryDirectory() as tmp:
            source = Path(tmp) / "prompt"
            source.write_text(self.render_instruction(instruction), encoding="utf-8")
            await environment.upload_file(source, prompt)
        result = await environment.exec(command=f"chmod 444 {prompt}", user="root")
        if result.return_code:
            raise RuntimeError("Could not stage the trial instruction")

        home = f"{self.stage}/home-{run_id}"
        archive = f"journal-{run_id}.tar"
        args = [
            self.executable,
            "run",
            "-",
            "--output-format",
            "json",
            "--model",
            self.model,
            "-c",
            f"providers.priority.roles.main=['{self.provider}']",
            "--permission-mode",
            self.options.permission_mode,
        ]
        context.metadata = {"verona_version": self.version()}
        completed = False
        try:
            result = await environment.exec(
                command=f"{shlex.join(args)} < {prompt}",
                env={**self.provider_env, "VERONA_HOME": home},
            )
            try:
                context.metadata["session"] = json.loads(result.stdout or "")["session"]
            except (TypeError, KeyError, ValueError):
                if not result.return_code:
                    raise RuntimeError("Missing Verona session ID") from None
            if result.return_code:
                raise RuntimeError(f"Verona exited with code {result.return_code}")
            completed = True
        finally:
            # A timeout or missing session JSON can follow billable requests.
            # Read the trial's usage even when the CLI never returned stdout.
            reported = False
            try:
                await self._report(environment, home, context)
                reported = True
            except Exception:
                if completed:
                    raise
                self.logger.warning("No Verona usage report for the failed run")
            finally:
                try:
                    await self._collect(environment, home, archive)
                    context.metadata["journal"] = archive
                except Exception:
                    if completed and reported:
                        raise
                    self.logger.warning(
                        "Verona trial stopped before journal collection"
                    )
