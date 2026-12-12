"""Exercise Verona's install, result accounting and failure behavior (#299)."""

import asyncio
import json
import shlex
import tempfile
import unittest
from pathlib import Path

from harbor.environments.base import ExecResult
from harbor.models.agent.context import AgentContext

from bench.harbor.adapter import Verona


class Trial:
    """Record adapter calls without starting a task or inheriting any secrets."""

    def __init__(self):
        self.prompts = []
        self.runs = []
        self.exit_code = 0
        self.archive_status = 0
        self.cancel = False
        self.usage_status = 0
        self.cost_usd = None
        self.session_json = '{"session": "example"}'
        self.usage_env = []

    async def upload_file(self, source_path, target_path):
        if "/prompt-" in target_path:
            self.prompts.append(Path(source_path).read_text())

    async def download_file(self, source_path, target_path):
        Path(target_path).write_bytes(b"synthetic journal")

    async def exec(self, command, env=None, user=None):
        if command.startswith("tar "):
            return ExecResult(return_code=self.archive_status)
        if command.endswith(" --version"):
            return ExecResult(return_code=0, stdout="verona 0.1.0\n")
        if " run - " in command:
            self.runs.append((command, env))
            if self.cancel:
                raise asyncio.CancelledError
            return ExecResult(
                return_code=self.exit_code,
                stdout=self.session_json,
                stderr="private-error",
            )
        if " usage " in command:
            self.usage_env.append(env)
            data = {
                "input_tokens": 11,
                "cache_read_tokens": 3,
                "cache_write_tokens": 7,
                "output_tokens": 5,
                "cost_usd": self.cost_usd,
            }
            return ExecResult(
                return_code=self.usage_status, stdout=json.dumps({"total": data})
            )
        return ExecResult(return_code=0)


class AdapterTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.logs = Path(tmp.name)
        self.environment = Trial()
        self.agent = Verona(
            logs_dir=self.logs,
            model_name="openai/fixture",
            binary=__file__,
            extra_env={
                "OPENAI_API_KEY": "dummy",
                "ANTHROPIC_API_KEY": "ignored",
                "VERONA_HOME": "/wrong",
            },
        )
        await self.agent.setup(self.environment)

    async def test_repeated_runs_receive_distinct_homes_and_private_archives(self):
        prompts = ["literal '$example'\nsecond line", "more text"]
        archives = set()
        homes = set()
        for prompt in prompts:
            context = AgentContext()
            await self.agent.run(prompt, self.environment, context)
            command, env = self.environment.runs[-1]
            self.assertNotIn(prompt, command)
            self.assertNotIn("dummy", command)
            self.assertIn(
                "providers.priority.roles.main=['openai']", shlex.split(command)
            )
            self.assertIn("--permission-mode default", command)
            self.assertEqual(set(env), {"OPENAI_API_KEY", "VERONA_HOME"})
            self.assertEqual(env["OPENAI_API_KEY"], "dummy")
            self.assertNotEqual(env["VERONA_HOME"], "/wrong")
            homes.add(env["VERONA_HOME"])
            self.assertEqual(context.n_input_tokens, 21)
            self.assertEqual(context.n_cache_tokens, 3)
            self.assertEqual(context.n_output_tokens, 5)
            self.assertIsNone(context.cost_usd)
            self.assertEqual(context.metadata["session"], "example")
            self.assertEqual(context.metadata["verona_version"], "0.1.0")
            archive = self.logs / context.metadata["journal"]
            self.assertEqual(archive.read_bytes(), b"synthetic journal")
            self.assertEqual(archive.stat().st_mode & 0o077, 0)
            archives.add(archive)
        self.assertEqual(self.environment.prompts, prompts)
        self.assertEqual(len(archives), 2)
        self.assertEqual(len(homes), 2)

    async def test_failure_and_timeout_preserve_available_journals(self):
        self.environment.exit_code = 1
        failure = AgentContext()
        with self.assertRaisesRegex(RuntimeError, "^Verona exited with code 1$"):
            await self.agent.run("fail", self.environment, failure)
        self.assertIn("journal", failure.metadata)
        self.assertEqual(failure.metadata["session"], "example")
        self.assertEqual(failure.n_input_tokens, 21)
        self.environment.cancel = True
        self.environment.cost_usd = 0.125
        cancelled = AgentContext()
        with self.assertRaises(asyncio.CancelledError):
            await self.agent.run("cancel", self.environment, cancelled)
        self.assertIn("journal", cancelled.metadata)
        self.assertNotIn("session", cancelled.metadata)
        self.assertEqual(cancelled.n_input_tokens, 21)
        self.assertEqual(cancelled.n_cache_tokens, 3)
        self.assertEqual(cancelled.n_output_tokens, 5)
        self.assertEqual(cancelled.cost_usd, 0.125)
        self.assertEqual(
            self.environment.usage_env,
            [{"VERONA_HOME": env["VERONA_HOME"]} for _, env in self.environment.runs],
        )

    async def test_missing_output_still_accounts_for_usage(self):
        self.environment.session_json = ""
        context = AgentContext()
        with self.assertRaisesRegex(RuntimeError, "Missing Verona session ID"):
            await self.agent.run("no output", self.environment, context)
        self.assertEqual(context.n_input_tokens, 21)
        self.assertIn("journal", context.metadata)
        self.assertNotIn("session", context.metadata)

    async def test_usage_failure_preserves_the_journal_and_original_cancellation(self):
        self.environment.usage_status = 1
        failed = AgentContext()
        with self.assertRaisesRegex(RuntimeError, "Could not report Verona usage"):
            await self.agent.run("missing usage", self.environment, failed)
        self.assertIn("journal", failed.metadata)
        self.environment.cancel = True
        cancelled = AgentContext()
        with (
            self.assertLogs(self.agent.logger, level="WARNING"),
            self.assertRaises(asyncio.CancelledError),
        ):
            await self.agent.run("cancel", self.environment, cancelled)
        self.assertIn("journal", cancelled.metadata)
        self.assertIsNone(cancelled.n_input_tokens)

    async def test_missing_journal_fails_success_but_preserves_existing_failure(self):
        self.environment.archive_status = 1
        with self.assertRaisesRegex(RuntimeError, "no readable project journal"):
            await self.agent.run("missing", self.environment, AgentContext())
        self.environment.exit_code = 2
        with (
            self.assertLogs(self.agent.logger, level="WARNING"),
            self.assertRaisesRegex(RuntimeError, "Verona exited with code 2"),
        ):
            await self.agent.run("fail", self.environment, AgentContext())


if __name__ == "__main__":
    unittest.main()
