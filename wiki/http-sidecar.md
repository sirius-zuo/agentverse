# HTTP Sidecar

## Purpose

`avs-agent`'s optional `http` feature serves native session routes and, when
configured, an A2A 1.0 JSON-RPC endpoint. The listener is started explicitly by
`AgentBuilder::with_http_server()`. A2A state is configured with
`AgentBuilder::with_a2a(config, task_store)` and uses the same native `Agent`
for invocation and resume.

## A2A binding

The service publishes a public Agent Card at
`GET /.well-known/agent-card.json` and receives JSON-RPC requests at `POST
/a2a`. Its advertised `supportedInterfaces` entry uses `JSONRPC`, protocol
version `1.0`, and the configured endpoint URL. It implements `SendMessage`,
`GetTask`, `ListTasks`, and `CancelTask`. Streaming, push notifications, and
file parts are not advertised. `A2A-Version: 1.0` is required on JSON-RPC
requests. Task states use the A2A ProtoJSON names, and message parts use the
standard top-level `text`, `data`, or `file` fields.

`returnImmediately: false` (the default) waits for completion or an input
gate. `returnImmediately: true` returns the accepted task and allows clients
to poll it with `GetTask`. A `Done(String)` result is published as text. A
configured structured-output validator may publish a valid JSON result as a
data part. An approved checkpoint publishes its persisted payload as JSON data
and its narrative as a separate text part.

## Native runtime and ownership

AgentVerse stores original typed input, receipts, task state, checkpoint data,
pending decisions, and artifacts in `A2aTaskStore`. It translates text and JSON
data parts into the native model input only when invoking the runtime. Runtime
session ownership uses the server-derived principal; caller-supplied user IDs
are not accepted by A2A. The configured service principal is independent of
the bearer secret, so deployments retain task ownership when rotating their
key. When bearer authentication is not configured, local loopback requests use
the explicit `local` principal. Agent Card discovery remains public.

HITL interruptions are persisted in the native session and task store before
`INPUT_REQUIRED` is returned. Typed `approval.response` parts are checked
against the currently pending request and its option IDs before the durable
decision claim and `Agent::resume`. An exact previously committed decision can
be recognized after restart only when its principal, task, request, message ID,
and payload identity match the stored decision receipt. A stale or conflicting
reply cannot initiate a new resume. Execution claims are durable and prevent
automatic replay of a run whose outcome became uncertain during a process
failure; operators must reconcile such an in-progress task.

## Native HTTP routes

The existing native routes remain separate from A2A:

| Route | Purpose |
|---|---|
| `GET /health`, `GET /ready` | Health and readiness probes |
| `POST /invoke` | Stateless single-turn invocation |
| `POST /v1/sessions` | Create a user-owned session |
| `POST /v1/sessions/{session_id}/messages` | Invoke a session |
| `GET /v1/sessions/{session_id}/messages` | List session history |
| `GET /v1/sessions/{session_id}` | Read session metadata |
| `DELETE /v1/sessions/{session_id}` | End a session |
| `GET /openapi.json` | Native HTTP OpenAPI document |

`API_KEY` applies bearer authentication to the HTTP service. The Agent Card is
the public discovery exception. Binding to a non-loopback address without a
key is rejected unless the deployment explicitly opts into insecure mode.

## Source anchors

- `avs-agent/src/http/mod.rs`
- `avs-agent/src/http/a2a/`
- `avs-agent/src/http/auth.rs`
- `avs-agent/src/http/session_routes.rs`
- `avs-agent/src/agent/builder.rs`
- `avs-agent/tests/a2a_http.rs`
