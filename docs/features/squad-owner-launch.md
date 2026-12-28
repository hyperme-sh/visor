# Linux owner session launcher

[HM-023](https://github.com/hyperme-sh/docs/blob/main/planning/roadmap.md)
uses the [Conductor stdio contract](https://github.com/hyperme-sh/conductor/pull/155).
The trusted session host explicitly selects a reviewed MCP profile containing
only the enabled stdio server `squad-owner`. Its command is `/usr/bin/conductor`
and its arguments are `["squad-mcp","/etc/hypermesh/conductor.json"]`.
The host manages this configuration, including the HTTP AIuditor endpoint.
Do not add profile environment, URL, headers or working directory overrides.

The authenticated launcher supplies three local secret values in the existing
session open request. Use `squad-owner-grant` for Conductor's JSON Grant from
the owner session and original assignment. Use `squad-aiuditor-token` and
`squad-aiuditor-tenant` for the matching service identity. Never request these
values from a model or put them in an MCP profile. Only the trusted host may
construct the grant. The session API does not mint credentials.

Visor consumes these inputs before opening the reusable vault. The child gets
the grant on a private pipe at fd 3 and only the two service environment
values. A grant above 16 KiB or the available pipe capacity fails closed.
Existing MCP discovery, tool approval and audit apply. Refresh uses the same
session. Reconnection requires a new session and new grant. Closing the session
drops the child. No launcher configuration is installed by default.
