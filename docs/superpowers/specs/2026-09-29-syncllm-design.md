# SyncLLM v1 design

Status: implemented for v1. `apply` configures a checkout; it does not change client files in the home directory, except the Claude Desktop registration.

Differences from this text: a memory record has no owner or revision field, because one installation has one owner and a correction creates a new record that supersedes the old one. A missing local binding and an unsupported capability are CLI reports, because the service does not know the machine. Onboarding time and Claude Desktop are not measured or tested yet.

## Purpose and agreed direction

SyncLLM helps people switch between coding agents and AI chats while working on multiple projects. Personal preferences, project decisions, session handoffs, MCP server definitions, and skills should follow the user with clear project boundaries.

The user owns syncllm.dev and selected a Rust service with PostgreSQL after considering SQLite and PostgREST. The product will be open source, lean, and designed for low latency. The initial repository is syncllm/syncllm.

Product promise: **Switch agents. Keep your context.**

Agreed scope includes instructions, preferences, MCP servers, and skills. The deployment defaults, integration targets, conflict rules, and release boundary below are proposals rather than previously approved requirements.

## First release boundary

Build for one person using several tools and projects. Provide a self-hosted service, local CLI, and adapters. Prefer a VPS deployment with two required services: the Rust application and PostgreSQL with pgvector. Managed hosting and team administration can follow evidence of demand.

Proposed initial integration targets are Claude Code and OpenCode for configuration and memory, plus Claude Desktop for an MCP-based chat memory experience. These are release targets, not a claim of existing compatibility. Publish tested client versions and capability differences. A chat client is not required to support installing local skills or arbitrary server configurations.

The release supports explicit memory capture and structured handoffs produced by the calling agent. Unattended transcript collection and server-side generative extraction are later features. This keeps the first usable product independent of a separate LLM API key.

Exclude offline multi-device writes, team roles, a skill marketplace, universal tool support, autonomous reflection, billing, and configuration of tool-specific permissions or model settings from v1.

## Architecture and boundaries

- **Rust service:** MCP over Streamable HTTP, versioned REST endpoints, identity and scope enforcement, configuration resolution, memory operations, and skill artifact distribution.
- **PostgreSQL:** authoritative records, revisions, provenance, integrity constraints, transactions, and retrieval. Use SQL for filtering and ranking; use pgvector when semantic retrieval is enabled.
- **Rust CLI:** project binding, configuration publishing, diff/apply/rollback, export/import, diagnostics, and a stdio MCP bridge to the service. Expose machine-readable JSON output.
- **Client adapters:** translate a resolved profile into each supported client's files and supported operations. They report unsupported capabilities explicitly.

Keep these boundaries inside one codebase and initially one executable with service, CLI, and MCP modes. No PostgREST, Redis, separate vector database, or always-on worker is required for the first release. If optional embedding jobs are introduced, a bounded worker can run in the service using a durable database job table.

The initial service serves a single owner, with distinct revocable client tokens stored as hashes and scoped to allowed projects and operations. A configured client cannot gain project access by changing a request parameter. TLS terminates at the deployment proxy. Third-party MCP credentials remain local to the relevant client; this is not a general credential vault or an MCP execution proxy.

## Configuration model

PostgreSQL holds the published authoritative configuration. TOML and Markdown are human-editable import/export representations. Local editing does not automatically publish changes or install them into other clients.

Resolution order is personal defaults, then project overrides, then machine-local bindings. Machine bindings resolve paths and credentials; they do not silently change shared policy.

Use stable identifiers for projects, MCP servers, skills, and instruction blocks. Bind a checkout explicitly to a project ID so renamed folders and worktrees do not create accidental projects. Only explicitly shared personal context is eligible across projects.

Merge semantics:

- Named instruction blocks are replaced by ID or explicitly disabled; distinct blocks retain a deterministic order.
- Typed preferences use project values when present and otherwise inherit defaults.
- MCP server entries and skill bindings are replaced as complete entries by ID, avoiding ambiguous merging of arguments, environment maps, or file trees.
- Every published revision has a parent version. Stale writes fail with a conflict; they never silently overwrite newer changes.

Configuration is user-authored and versioned. Memory cannot mutate configuration implicitly. An inferred preference can be stored as a memory or proposed as a configuration edit.

## MCP server definitions

A shared definition contains a stable ID, transport, command and arguments for local stdio servers or URL for remote servers, enabled state, and references for credentials and machine paths. Arguments remain arrays rather than shell command strings.

The CLI resolves environment or local credential references on the destination machine. Secret values are not uploaded in shared profiles, exports, logs, or diffs. Importing existing configuration identifies literal credentials and requires local binding rather than publishing them.

Adapters register definitions with clients; they do not execute every registered server or synchronize OAuth refresh tokens. Authentication flows remain owned by the consuming client. A remotely hosted chat cannot execute a local stdio command: report that capability as unavailable rather than claiming portability.

The SyncLLM memory server itself is one MCP registration. Other MCP definitions are user-managed configuration, not tools automatically re-exposed by SyncLLM.

## Skills

A skill is a complete directory containing SKILL.md and its supporting resources. Preserve the directory and relative paths; copying only the main Markdown file is insufficient.

Store immutable skill versions with ID, source reference, resolved revision, content digest, and a file manifest. Accept a local directory or an explicitly selected Git repository subdirectory. Resolve Git sources to a commit at import, and never silently follow a moving branch at install time.

For the initial small artifacts, store file contents in PostgreSQL; enforce a 10 MiB total size limit per skill version. Reject paths escaping the skill root and links that escape it. Track file modes needed by scripts. Do not run scripts during import or installation.

Adapters materialize selected versions in supported skill locations and validate the portable Agent Skills fields. Tool-specific metadata and dependencies are preserved and reported; they are not assumed to have identical meaning in every client. Unsupported clients receive an explicit compatibility report rather than having all skill text injected into every conversation.

Updating a skill changes its binding to a new immutable version. Rollback restores the previous binding and files. Removing a binding deletes only files still matching SyncLLM's managed manifest; local edits are conflicts.

## Safe, reproducible local application

The normal flow is publish, resolve, preview, then explicitly apply. Publishing a remote profile alone never changes local executable configuration.

For each client, retain the last applied revision, hashes of managed entries/files, and a local recovery journal. Preserve unrelated settings. Refuse to overwrite colliding user-managed entries or files changed since the previous application. Show the conflicting paths and required resolution.

Stage and validate files before atomic replacement of each file. A multi-file update is not globally atomic: journal progress, restore backups on failure where safe, and report any unresolved partial state. Reapplying an unchanged revision must produce no diff. Report when a client restart is needed.

## Memory and handoffs

Memory records have an ID, owner, project or explicitly personal scope, type, content, source, timestamps, revision, and optional superseded record. Types initially cover decisions, conventions, pitfalls, and handoffs. Agent-generated summaries are labeled as such.

Expose remember, recall, handoff, and forget through both REST and MCP, backed by the same application operations. Writes accept idempotency keys. A handoff records the current objective, completed work, remaining work, and relevant source references; it is not an assertion that unchecked work is correct.

Recall enforces access and project boundaries before selecting results, excludes deleted or superseded entries by default, and returns sources within a caller-supplied context budget. Treat retrieved content as evidence, not authoritative instructions.

Start with PostgreSQL full-text retrieval. Optional embeddings add semantic retrieval with a declared provider, model, and dimension; indexing can happen asynchronously. A missing provider or failed embedding job leaves lexical retrieval available and reports indexing status. No generative model call is required for ordinary storage or lexical recall.

Forget removes live content and derived indexes and leaves a content-free deletion marker for stale clients. Backups follow a disclosed retention policy; live deletion is not represented as immediate erasure of every backup.

## Availability and error behavior

Installed configuration and skill files remain usable when the service is unavailable. Publishing and remote recall fail clearly; v1 does not queue offline mutations or merge independent offline histories.

Differentiate authentication failure, forbidden project, unsupported client capability, configuration conflict, missing local binding, unavailable service, and indexing failure. Return structured errors with retry guidance where meaningful. Bound requests, artifact sizes, database work, and network timeouts. Do not report partial configuration application as success.

## Validation and release evidence

Use focused automated checks for critical configuration resolution, conflict detection, tenant/project authorization, idempotency, skill path handling, transaction behavior, memory correction/deletion, and adapter preservation/rollback. These concern core controller/library behavior rather than incidental presentation.

Release acceptance:

1. Publish a personal package-manager preference, override it for one project, and explain the effective values with their sources.
2. Apply the same MCP definitions and pinned skill to both coding clients, preserving unrelated configuration and reporting unresolved dependencies.
3. Reapply without changes and get an empty diff; edit a managed file manually and get an explicit conflict.
4. Save a sourced decision and handoff in one client, retrieve them in the other, and demonstrate that an unrelated project's data is excluded.
5. Retrieve the permitted project memory from the chat target through MCP. Do not equate this with chat skill/configuration installation.
6. Correct, delete, export, and re-import records with defined identity/conflict behavior. Imports validate before mutation and do not overwrite existing IDs without an explicit resolution.
7. Demonstrate service failure without damaging installed configuration.

Proposed onboarding target: a new user completes a two-client handoff within five minutes after prerequisites are available. Report deployment setup time separately. Benchmark warm and cold retrieval, end-to-end latency, memory use, and retrieval usefulness at 10k and 100k records, with hardware, corpus, concurrency, and embedding costs disclosed. Establish performance targets from measurements before making comparative speed claims.

## Delivery order and commercial hypothesis

First deliver memory recall: project scope, remember/recall/forget, lexical and optional semantic retrieval, and a recall evaluation corpus with measured results. Then deliver the vertical configuration path: project identity, revisions, resolution, MCP definitions, pinned skills, and two adapters. Then deliver handoffs and the chat connection. Each milestone must be usable end to end; avoid building a general plugin marketplace or sync engine first.

Keep the self-hosted core open source. Managed hosting, reliable backups, and shared access across machines are possible paid conveniences, not validated willingness to pay. The license selection is a separate release decision; this document does not add a license or claim one is already chosen.

## Research informing this proposal

- [Hindsight repository](https://github.com/vectorize-io/hindsight) and [storage](https://hindsight.vectorize.io/developer/storage): Hindsight already offers an open-source PostgreSQL memory system. Differentiation must be demonstrated through the user experience and measured footprint.
- [Hindsight integrations](https://hindsight.vectorize.io/sdks/integrations/coding-agents): MCP alone does not supply the full capture and injection experience.
- [PostgREST](https://docs.postgrest.org/en/stable/): generated data APIs are viable; the selected Rust service also needs to own client integration behavior.
- [Agent Skills specification](https://github.com/agentskills/agentskills/blob/main/docs/specification.mdx): preserve skill directories and supporting resources, and distinguish shared format from client-specific capabilities.
- [Claude Code skills](https://code.claude.com/docs/en/skills), [Claude Code MCP](https://code.claude.com/docs/en/mcp), [OpenCode skills](https://opencode.ai/docs/skills/), and [OpenCode MCP](https://opencode.ai/docs/mcp-servers/): starting references for adapter implementation; verify exact supported versions during implementation.
- [MCP transports](https://github.com/modelcontextprotocol/modelcontextprotocol/blob/main/docs/specification/2026-07-28/basic/transports/index.mdx): local stdio and remote HTTP need separate connection paths and version compatibility checks.
- [Lenny / Hila Qu](https://www.youtube.com/watch?v=7l1fIxk7SnA) and [MAKE](https://readmake.com): short time to value and narrow initial scope inform the onboarding target and delivery order. These are product hypotheses, not evidence of demand for SyncLLM itself.
