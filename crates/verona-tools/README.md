# Tool sources

Hosts can attach an implementation of `ToolSource` to the session's `ToolRegistry`. A fixed registry of built-in tools already implements this interface. For a remote source, return its current local definitions from `list` and send calls to its `call` method with the supplied operation context. The host assigns the source's namespace and trust.

Attach a source with `attach_source`. For example, the MCP server `code` and the extension `editor` can each list `search`. Their model-visible names are `mcp__code__search` and `editor__search`. The registry passes the local name `search` to each implementation. Use `SourceTrust::Untrusted` for sources whose read-only or concurrency hints the host cannot verify. Such tools receive conservative behavior hints and use an external namespace.

A dynamic source returns a Tokio watch receiver from `subscribe` and sends a notification when its catalogue changes. At a session boundary that permits tool updates, call `refresh_source`. Verona lists once for pending changes and atomically replaces that source's entries. Invalid lists leave the previous catalogue available and can be retried. A closed watch channel removes the source. The host can also call `detach_source` explicitly. Previously captured definition lists and registry snapshots retain their original ordering and content.

## Connecting an MCP server

Use `verona_mcp::McpSource::connect(endpoint, lifecycle, timeout)` to connect an approved server. For a local process, `Endpoint::Stdio` takes a program, its argument vector, a working directory and the host's credential environment policy. For Streamable HTTP, pass the server URL to `Endpoint::Http`. The timeout covers the handshake and initial notification subscription.

Choose `Lifecycle::Initialize` for a stateful 2025 server or `Lifecycle::Discover` for a stateless 2026-07-28 server. `Lifecycle::Auto` negotiates with either. Wrap the connected source in an `Arc` and pass a clone to `registry.attach_source(ToolOrigin::mcp("code"), SourceTrust::Untrusted, source.clone()).await`. Use `Trusted` only when the host can rely on the server's advertised behavior. The registry uses these hints for permissions and scheduling.

Keep the source handle to query `health().await`, request a fresh connection with `restart().await`, or close it with `shutdown().await`. A failed call reports its error. A later call or listing can reconnect, and catalogue change notifications continue across that restart. Cancelling a tool's operation context cancels its outstanding MCP request.
