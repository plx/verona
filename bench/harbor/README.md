# Verona on Harbor

Use [Harbor](https://docs.harborframework.com/) to run Verona inside a
Linux task environment. The installed agent uploads a local Linux binary,
passes the task instruction to `verona run -` on standard input and returns
control to Harbor's verifier. The adapter targets the Harbor interface used
by Terminal-Bench and SWE-bench. The synthetic checks below exercise the
adapter without downloading a benchmark or contacting a model provider.

## Local setup

From the repository root, install Harbor in an isolated environment.
The checks use Python 3.13, Docker with Compose and Buildx, and a Linux
binary matching the architecture of the task image. The image needs Bash,
tar and a compatible C library.

```sh
uv venv --python 3.13 target/harbor-venv
. target/harbor-venv/bin/activate
uv pip install -r bench/harbor/requirements.txt
export HARBOR_TELEMETRY=0 LITELLM_LOCAL_MODEL_COST_MAP=True
python -m unittest discover -s bench/harbor/tests -v
```

On a Linux host that matches the task image, use
`cargo build --locked -p verona-cli` and set `binary=$PWD/target/debug/verona`.
On a Mac, build for Linux in a temporary container. This example sends
only committed workspace manifests and crates into the local builder.

```sh
mkdir -p target
binary="$PWD/target/verona-linux"
git archive HEAD -- Cargo.toml Cargo.lock crates |
  docker run --rm -i -w /build rust:1.101.0-slim-bookworm sh -ec '
    tar -xf -
    apt-get update >&2
    apt-get install -y --no-install-recommends g++ cmake make pkg-config libssl-dev >&2
    CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo build --locked -p verona-cli >&2
    target/debug/verona --version >&2
    cat target/debug/verona
  ' > "$binary"
```

## Check the adapter without a key

Point `DOCKER_HOST` at a local Unix socket if your runtime uses a path other
than `unix:///var/run/docker.sock`. Choose a new output directory each time.

```sh
python bench/harbor/tests/check.py --binary "$binary" --output target/harbor-smoke
```

Harbor runs three tasks sequentially. One writes a literal string, one
copies a file after reading it, and one reads and edits text. Each task
container has only loopback networking. A local HTTP fixture streams
scripted Anthropic events. Building the image can download public layers.
The check starts Harbor with a fresh home and only the Compose and Buildx
plugins from `~/.docker/cli-plugins`, if present. Use
`--docker-plugins DIR` for a different installation.

The check requires each verifier to return 1, compares reported token
counts to the script and reads the matching session database from each
archive to confirm the number of completed invocations and tool calls.
These values establish that the adapter works. They say nothing about
model quality or benchmark scores.

## Run an installed task

Set `task` to a local Harbor task directory. The example assumes the task
environment already has access to the chosen model. Real requests can
incur charges. The separate [baseline issue](https://github.com/plx/verona/issues/301)
requires owner approval before running a paid evaluation.

```sh
PYTHONPATH="$PWD" harbor run --path "$task" --env docker \
  --agent bench.harbor.adapter:Verona --agent-kwarg "binary=$binary" \
  --model anthropic/claude-opus-5-5 --n-concurrent 1
```

Use `anthropic/<id>` or `openai/<id>` to select the main role's provider
and model. The adapter forwards only the selected provider's explicit
Harbor agent environment values for its API key and base URL. It never
looks up host credentials. Provision credentials only in a trusted
environment. Harbor job configurations and shell history can retain
literal command-line values.

The default permission mode follows Verona's ordinary headless rules.
Use `--agent-kwarg permission_mode=accept-edits` for edits inside the
working directory. `plan` is read only. Use `bypass` only when the isolated
task is allowed to run arbitrary commands. The smoke test uses
`accept-edits`.

Each run receives a fresh `VERONA_HOME`. Its Harbor agent metadata records
the binary version and, when available, the session ID and archive name. A private
`agent/journal-*.tar` holds `data/projects`, including session databases,
objects and the catalog. Collection is attempted on failure and timeout
while the environment remains available. Treat these archives as sensitive
task data, keep them local and inspect untrusted archives in isolation.

The adapter reads `verona usage --all --json` from that home so child
sessions count too. If a trial times out or returns no session ID, the adapter
still attempts to read completed usage before collecting the journal.
Input includes uncached tokens, cache reads and cache
writes. Harbor's cache counter reports reads. Cost is Verona's catalog
estimate when available, including on scripted runs. It does not establish
that a provider billed the request.
