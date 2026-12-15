# Changelog

All notable changes to **YunqiAgent** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [3.0.0] - 2026-12-15

YunqiAgent 3.0.0 marks the evolution from a single-machine assistant (`0.1.0`) into a long-running partner-grade autonomous runtime with adaptive two-stage context compaction, unified cross-device gateway, dual-track persona/actor engine, and constrained task delegation.

### Added

- **Partner Evolution (`028_partner_evolution.sql`, append-only)**
  - **Memory lifecycle & context-aware reranking** (`yq-memory`): conflict detection and automatic `superseded` demotion (protecting operator-confirmed facts), background sleep consolidation with reversible soft-forgetting cold archive (`mem consolidate`, `mem archived`, `mem restore`, `mem audit`), `memory_recall_stats`, `partner_audit_log`, and post-RRF context-aware reranking with near-duplicate suppression.
  - **Three-layer partner memory & long-term relationship state** (`yq-actor`): unified `memory_anchors` schema for open loops, shared experiences/inside jokes, and relationship graph; `RelationshipState` injected only in the dynamic tail to preserve KV-cache fixed prefix byte stability.
  - **Bidirectional human-like interaction**: `[tool 11] ask_user` active clarification tool, presence/room-reading adaptive pacing (`presence.rs`), `AsyncBurstDebouncer` burst aggregation, multi-bubble typing cadence, and Anti-OOC fault fallback wired across REPL, QQ/OneBot, QQ Official, Desktop stdio, and Gateway.
  - **Proactive presence & outbox routing** (`yq-life`): 24-hour activity histogram interruptibility scoring (`partner_presence`, `partner_proactive_log`), warm acquaintance share rewriting, and cross-process multi-channel `partner_outbox` with atomic claim and fallback rerouting.
  - **Multimodal vision & remote tiered authorization**: OpenAI Vision `image_url` + local image base64 encoding with graceful downgrade for text-only models; `[remote_auth]` read-only admin tools + `/request-write` & `/confirm <code>` two-step write gate.
  - **Built-in behavior & partner-sense evaluation suite**: expanded `state eval-report` to 14 offline regression cases (7 behavior quality + 7 partner-sense).
- **Context Compaction Engine v2 (`029_compaction_checkpoints.sql`, append-only)**
  - Model-window-adaptive watermarks (`[compaction]` config + built-in model family table + suffix parsing).
  - Two-stage compaction pipeline: Stage 1 zero-LLM-cost `[OBS_MASKED]` observation masking with on-disk trace pointers + Stage 2 structured 6-slot semantic summary with deterministic zero-failure fallback and bidirectional tool-call group boundary preservation.
  - Multimodal image token estimation and fix for `Message::tool` double-counting.
  - Pre-compaction memory flush (`extract_pre_compaction_memories` -> `remember_resolving`) with prompt-injection and credential filtering.
  - Persistent `compaction_checkpoints` and unified cross-restart session restoration across all five interactive/service entry points.
- **Unified Cross-Device HTTP + WebSocket Gateway (`yunqiagent gateway`)**
  - REST endpoints (`/health`, `/api/v1/status`, `/api/v1/sessions`, `/api/v1/sessions/:id/messages`, `/api/v1/chat`, `/api/v1/audit`, `/api/v1/memory/:id/restore`) and `/ws` real-time session sync & `partner_outbox` proactive push.
- **Dual-Track Actor Engine (`yq-actor`) & Self-Maintainable Persona (`yq-core::persona`)**
  - Dual-track routing (Actor track for casual conversation + Worker track for engineering tasks), external mood/energy state machine, `persona` tool self-maintenance with prompt-injection guard, safety baseline lock, versioned snapshots, and `persona rollback`.
- **Constrained Autonomy (2.0-D), Distributed Hub/Master/Worker & Tools**
  - Constrained goal delegation policies, Bayesian experience scoring, `life remind` scheduled reminders, REPL auto-archive & `repl --continue`.
  - Protocol v3 Master/Worker lease fencing, foreground read-only `fetch` and `search` tools, and multi-architecture release packaging (`linux-x86_64`, `linux-arm64`, `windows-x86_64`, `windows-x86`, `windows-arm64`).

### Changed

- **Unified Cross-Platform Config Home Resolution (`HOME` → `USERPROFILE`)**: centralized home/config directory resolution in `yq-distributed::paths` and wired `yq-cli`, `yq-worker`, `yq-core`, `yq-life`, and `yq-heartbeat` onto the same non-empty `HOME` → `USERPROFILE` fallback order, eliminating Windows CLI vs Worker config divergence.
- **Workspace Version**: bumped `[workspace.package].version` and all 19 workspace crates (`Cargo.lock`) from `0.1.0` to `3.0.0`.
- **Release Pipeline (`.github/workflows/release-packs.yml`, `scripts/package-first-usable.sh`, `packaging/`)**:
  - Added `v3.*` tag trigger and `workflow_dispatch` version input.
  - Replaced hardcoded `--prerelease` with automatic tag-based detection (tags containing `-`, such as `v3.0.0-rc.1`, are marked prerelease; stable tags like `v3.0.0` publish as regular releases).
  - Updated default pack version and packaging documentation (`PACK-README.md`, `RELEASE-NOTES.md`) to `3.0.0`.

### Security

- **Gateway Fail-Closed Auth**: `yunqiagent gateway` now refuses to start when bound to a non-loopback IP address with an empty `auth_token` (eliminating unauthenticated LAN/public exposure of host tools).
- **Gateway Per-Session Concurrency Lock**: concurrent chat turns targeting the same `session_id` (HTTP `/api/v1/chat` or WS `chat`) are serialized/guarded with a per-session lock returning HTTP `409 Conflict` / WS `busy` instead of racing on `sessions` and `compaction_checkpoints`.
- **Gateway HTTP Read Timeout & Body Limit**: added bounded read timeouts for HTTP header/body parsing (`408 Request Timeout`), strict `413 Payload Too Large` rejection for bodies exceeding 1 MiB, and `yq_redact::redact_secrets` sanitization on error responses.
- **Credential Redaction & Workspace Boundaries**: unified secret redaction (`yq-redact`), static shell command guard (`shell_guard`), and OneBot non-loopback auth enforcement.

### Known Boundaries

- **DIST-04 hardware soak**: cross-machine disconnect drill and 2h/6h/24h real power-loss soak have not yet been executed on dual physical hosts; all executor adapters currently remain `replay_capability = unproven`.
- **Experimental / Roadmap crates (`GAP-09` / `GAP-12`)**: `yq-plugin` is retained in 3.0.0 as an experimental standalone library crate (not wired into `yunqiagent` runtime; hot-plug integration is deferred to 3.1; optional `--features wasm` uses `wasmtime 51` requiring `rustc >= 1.97`, isolated from the workspace `1.90.0` pin in `rust-toolchain.toml`); `yq-mcp` client (`GAP-12`) is formally excluded from 3.0.0 / 3.0.x and deferred to the 3.1 roadmap alongside `yq-plugin` runtime wiring (`mcp_servers.toml` is not loaded in 3.0.0; see `docs/mcp-roadmap.md`).
- **Windows experimental support (`GAP-10`)**: CLI and Worker now share unified `HOME` → `USERPROFILE` config fallback, but Windows release packs and `scripts/quickstart.ps1` have only undergone CI builds and static checks (no real Windows host smoke test yet), and Windows Job Object process-tree cleanup currently covers only `yunqiagent-worker` (not `yq-core` bash/backup or `yq-hub`).

---

## [0.1.0] - Baseline

- Initial Rust workspace (`yq-db`, `yq-memory`, `yq-core`, `yq-llm`, `yq-cli`, `yq-tui`, `yq-onebot`, `yq-qq`, `yq-qqofficial`, `yq-hub`, `yq-master`, `yq-worker`, `yq-life`, `yq-distributed`, `yq-usage`, `yq-redact`, `yq-heartbeat`, `yq-plugin`).
- PostgreSQL + pgvector hybrid memory storage, KV-cache fixed-prefix assembly, core Agent tool loop, REPL/TUI/QQ/Desktop-stdio entry points, and first-usable packaging scripts.
