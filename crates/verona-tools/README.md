# Tool sources

Hosts can attach an implementation of `ToolSource` to the session's `ToolRegistry`. A fixed registry of built-in tools already implements this interface. For a remote source, return its current local definitions from `list` and send calls to its `call` method with the supplied operation context. The host assigns the source's namespace and trust.

Attach a source with `attach_source`. For example, the MCP server `code` and the extension `editor` can each list `search`. Their model-visible names are `mcp__code__search` and `editor__search`. The registry passes the local name `search` to each implementation. Use `SourceTrust::Untrusted` for sources whose read-only or concurrency hints the host cannot verify. Such tools receive conservative behavior hints and use an external namespace.

A dynamic source returns a Tokio watch receiver from `subscribe` and sends a notification when its catalogue changes. At a session boundary that permits tool updates, call `refresh_source`. Verona lists once for pending changes and atomically replaces that source's entries. Invalid lists leave the previous catalogue available and can be retried. A closed watch channel removes the source. The host can also call `detach_source` explicitly. Previously captured definition lists and registry snapshots retain their original ordering and content.
