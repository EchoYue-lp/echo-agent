# Managed ACP v1 sessions

Enable the `acp` feature and use `AcpAgentAdapter::managed` with an `AcpManagedHost` when an editor or process needs durable conversations. The original `new` and `with_config` constructors retain their existing capability set.

## Run the example

Use this command in the framework repository. The example uses a temporary directory, an official client and a scripted model.

```sh
cargo run --locked -p echo-agent-learning --example demo73_acp_sessions --features acp,testing
```

The host implements `AcpHostFactory::create` and returns one independent `ReactAgent` per session. Bind the original working directory, configured model and access policy. Validate all MCP declarations. The optional `human-loop` feature provides `AcpPermissionProvider::for_session` for one-time decisions and negotiated session forms.

## Behavior

The managed profile supports initialization, authentication status, host-provided login and logout, session options, creation, listing, titles, mode and model selection, prompts, streamed updates, cancellation, loading, resuming, closing and deleting. Check the negotiated capabilities before using optional features. Initial options are validated before opening a session. System instructions use text-only append mode. A read-only host cannot be upgraded through a session option.

`session/load` restores context and replays public history. `session/resume` restores context without that replay. Closing releases the running agent and retains its history. Close the session before deleting its record. See [session setup](https://agentclientprotocol.com/protocol/v1/session-setup) and [configuration options](https://agentclientprotocol.com/protocol/v1/session-config-options).

## Storage and lifetime

Keep the private state directory outside all working directories. Use a separate namespace per user and provider configuration. Model checkpoints may include private provider state. Each live session holds an exclusive file lock. Snapshots are limited to 64 MiB. Recovery checks the original identity, directory, tool result pairing and turn sequence. A pending turn with an unknown result is never automatically submitted again.

Retain `close_owner()` before consuming the adapter. Inspect transport and cleanup results separately. Mobile clients should disconnect from the event subscription while a persistent host holds the ACP connection. See [ADR 0128](../adr/0128-managed-acp-sessions.md).
