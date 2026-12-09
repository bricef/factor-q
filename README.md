# factor-q

A single-tenant, self-hosted agent runtime for designing, operating, and evolving multi-agent systems that deliver on large, ongoing projects.

factor-q is not a chatbot or an interactive coding assistant. It is a continuously running, event-driven agent orchestrator where human interaction is one input among many. Where most agent harnesses serve the build part of the lifecycle, factor-q is built for continuous operation of ongoing processes — see the [Vision](VISION.md#core-thesis).

## Key properties

- **Event-driven** — every agent interaction is an event on a NATS-based event bus, enabling auditing, replay, and debugging
- **Model-agnostic** — each agent in a graph targets the model best suited to its task, mixing providers freely
- **Headless-first** — runs as a persistent server (`fqd`); the `fq` CLI and the web dashboard are clients of the runtime
- **Cost-aware** — budget limits and spending controls built in from the start
- **Extensible** — external tools over MCP; agent definitions as Markdown files (graph definitions as YAML are decided, not built)

## Documentation

- [Status](STATUS.md) — what runs today, where the project is, what comes next
- [Milestones](MILESTONES.md) — the states the project is working towards, what each means, and how to tell it has been reached
- [Security posture](SECURITY.md) — current security limitations and vulnerability reporting
- [Quickstart](QUICKSTART.md) — clone to running agent in under ten minutes
- [Vision](VISION.md) — what factor-q is and why it exists
- [Architecture](ARCHITECTURE.md) — core subsystems and implementation
- [Design principles](docs/design/committed/design-principles.md) — cross-cutting rules that guide design decisions
- [Contributing](CONTRIBUTING.md) — development setup, test tiers, code conventions
- [Agent authoring guide](docs/guide/agent-definitions.md) — write your first agent
- [Reasoning models](docs/guide/reasoning-models.md) — what happens to a model's reasoning per provider and route, and where it does not yet carry
- [Reducer harness guide](docs/guide/reducer-harness.md) — the suspend/resume-capable execution path that drives every invocation
- [Operating the daemon](docs/guide/operating-the-daemon.md) — [notification and alert vocabulary](docs/guide/operating-the-daemon.md#notifications-and-alerts), stop and redeploy (`fq down`; relaunch after stopping to redeploy), hot-reload (`fq reload`) a running daemon cleanly, and re-derive its projection from the event stream (`fq projection rebuild`)
- [Content storage (fq-cas)](services/fq-store/README.md) — the content-addressed store CLI + library (Phase 2 pillar #2)
- [Event schema](docs/design/committed/event-schema.md) — the event model everything is built around
- [Agent orchestration tools](docs/design/aspirational/agent-orchestration-tools.md) — wishlist for primitives to coordinate multi-agent work (graph substrate, handles, sinks, fragment library)
- [Worker-side ergonomics](docs/design/aspirational/worker-side-ergonomics.md) — primitives for what an agent has, knows, and controls while executing (introspection, checkpoints, structured errors)
- [Edge token lifecycle](docs/design/aspirational/edge-token-lifecycle.md) — the mechanism behind draft [ADR-0039](docs/adrs/draft/0039-edge-tokens-expire-refresh-and-revoke.md): how edge tokens expire, refresh, pair a client on the daemon's host, are revoked and survive a restore (not built)
- [Storage and scaling](docs/design/committed/storage-and-scaling.md) — sizing analysis for NATS and SQLite
- [Storage garbage collection](docs/design/committed/storage-garbage-collection.md) — the lock-free online-reclaim protocol for the CAS (M1c)
- [Reference workloads](docs/design/committed/reference-workloads.md) — concrete agent workloads (Canopy, TradingAgents) we use as design touchstones
- [ADRs](docs/adrs/) — architectural decision records ([accepted](docs/adrs/accepted/), [draft](docs/adrs/draft/))
- [Phase 1 (closed)](docs/plans/closed/2026-04-02-phase-1-foundation.md) — what shipped in the walking skeleton
- [Phase 2 product plan (parked)](docs/plans/active/2026-04-11-phase-2-mcp-and-memory.md) — MCP, memory, and skills; not the production-readiness Phase 2
- [Issues](https://github.com/bricef/factor-q/issues) — deferred work and the dispatch queue

## Technology

- **Runtime:** Rust
- **Event bus:** NATS + JetStream
- **Projections:** SQLite
- **Agent definitions:** Markdown with YAML frontmatter
- **Graph definitions:** YAML with JSON Schema (decided in ADR-0012, not built)

## Project structure

```text
factor-q/
├── Cargo.toml                 The single Cargo workspace (#194) — every Rust
│                              crate below shares one Cargo.lock and target/
├── services/fq-runtime/       Runtime crates
│   └── crates/
│       ├── fq-agent/            agent definitions (model, parser, registry)
│       ├── fq-cli/              the fq operator client (CLI commands)
│       ├── fq-daemon/           the fqd daemon binary (boot, host, control)
│       ├── fq-edge/             authenticated generic edge (wire transport)
│       ├── fq-ops/              operation-registry contract crate
│       ├── fq-runtime/          core library (bus, executor, projection, dispatcher)
│       └── fq-tools/            built-in tools and sandbox enforcement
│
├── services/fq-store/         Content-addressed storage + index (fq-cas CLI)
├── services/fq-dashboard/     Operator dashboard (read-only web surface)
├── services/fq-test-support/  Test-only helpers shared across services
│
├── infrastructure/            Deployment and local dev
│   ├── docker-compose.yml       NATS + JetStream
│   └── nats/                    NATS server configuration
│
├── adapters/                  Standalone trigger adapters — talk to factor-q
│   ├── fq-cron/                 durable cron scheduler (Go)
│   └── github-watcher/          polls a repo for `status:ready` issues (Go)
│
├── agents/examples/           Sample agent definitions
├── tests/smoke/               End-to-end smoke tests against a real LLM
├── ops/dogfood/               The dogfood deployment: compose stack, deploy,
│                              backup and restore scripts, runbook
├── tools/                     fq-lint (size ratchets), fq-metrics (attempt ledger)
│
├── docs/
│   ├── adrs/                  Architectural decision records
│   ├── design/                Event schema, storage and scaling specs
│   ├── guide/                 User-facing guides (agent authoring)
│   └── plans/                 Phase plans (active + closed)
│
├── VISION.md
├── ARCHITECTURE.md
├── CONTRIBUTING.md
└── README.md
```

## Install

Pre-built binaries for Linux (x86_64 and aarch64) and Apple Silicon macOS are on the
[releases page](https://github.com/bricef/factor-q/releases); the first is
[`v0.0.1`](https://github.com/bricef/factor-q/releases/tag/v0.0.1). The installer picks the bundle for your platform,
verifies its checksum, and installs `fq`, `fqd` and `fq-cas` into `~/.local/bin`:

```sh
curl -fsSL https://raw.githubusercontent.com/bricef/factor-q/main/install.sh | sh
```

A checksum says a download is intact, not where it came from. Every release after
`v0.0.1` also carries a build-provenance attestation, signed through Sigstore: a
statement that this repository's `release.yml` built each bundle from the release's
tagged commit. To check a bundle you downloaded, with the
[GitHub CLI](https://cli.github.com/):

```sh
gh attestation verify factor-q-<version>-<target>.tar.gz \
  --repo bricef/factor-q \
  --signer-workflow bricef/factor-q/.github/workflows/release.yml \
  --source-ref refs/tags/v<version>
```

It fails unless an attestation for that file's digest was signed by that workflow,
run for that tag.

The binaries need a NATS server with JetStream, and `fq init` writes a project with a
`docker-compose.yml` that runs one locally. factor-q is pre-alpha: see
[STATUS.md](STATUS.md#maturity-pre-alpha) before depending on it.

To build from source instead, as in the [Quickstart](QUICKSTART.md):

```sh
git clone https://github.com/bricef/factor-q.git
cd factor-q
just up
```

This starts NATS+JetStream in Docker and builds `fq` and `fqd`. Use it through `just fq`:

```sh
mkdir my-project && cd my-project
just fq init                            # writes fqd.toml, fq.toml, agents/, sample agent
export ANTHROPIC_API_KEY='sk-ant-...'

just run                                # (another terminal) start the daemon —
                                        # on its first run it prints a fingerprint
                                        # and writes the admin token to
                                        # ~/.local/state/factor-q/edge/admin.token
just fq connect 127.0.0.1:9472 --token "$(cat ~/.local/state/factor-q/edge/admin.token)"

just fq trigger sample-agent "Hello."   # run the agent
just fq events tail                     # watch events
```

Every `fq` verb answers over the daemon's authenticated edge, so the daemon
has to be up and this client has to be paired with it before any of them
work.

## Getting started

See [QUICKSTART.md](QUICKSTART.md) for the full step-by-step path from a fresh clone to a running agent with event-trail inspection. The short version:

```sh
just up                                 # NATS + build
mkdir my-project && cd my-project
just fq init                            # writes fqd.toml, fq.toml, agents/, sample
export ANTHROPIC_API_KEY='sk-ant-...'
just run                                # (another terminal) start the daemon
just fq connect 127.0.0.1:9472 --token "$(cat ~/.local/state/factor-q/edge/admin.token)"   # written once, at first run
just fq trigger sample-agent "Hello."   # run the agent
just fq events tail                     # watch events
```

For development setup and test tiers, see [CONTRIBUTING.md](CONTRIBUTING.md).

## Prior Art

- [Crush](research/crush.md) — architecture analysis
- [OpenCode](research/opencode.md) — architecture analysis
- [open-agent.io](https://open-agent.io/)

## License

factor-q is licensed under the [Business Source License 1.1](LICENSE). Personal, non-commercial use by individuals is free; any organizational or commercial use requires a commercial license — contact `licensing@factorq.top`. Each release converts to Apache-2.0 four years after publication.
