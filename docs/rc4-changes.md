# Homecoming IV RC4 Changes

Base: `feat/homecoming-iii-rc3` (`4da89e442c210e456bb2e78173035e24cdd9903b`, runtime `1274ca7`).
Branch: `feat/homecoming-iv-rc4-gemini`.
No schema migrations added beyond RC3a `048_scoped_history.sql`.

## Key Fixes

1. **Dual-ledger `action_receipts` poison-row fix (`crates/yq-cli/src/agent.rs`)**:
   - Releases `self.checkpoint` mutex guard before awaiting recovery persistence.
   - Marks reserved `action_receipts` rows as `state='error'` when `checkpoint.save`, `turn.reserve`, or `Source::from_input` fails before tool dispatch, preventing permanent `state='unknown'` rows that block future retries.
   - If `turn.effect` fails after tool execution, records the real tool outcome in `action_receipts` before propagating the error.

2. **Proposal-status & natural-language confirmation (`crates/yq-cli/src/agent.rs`, `crates/yq-cli/src/handoff.rs`)**:
   - Local explicit surfaces (`desktop`, `tui`, `repl`) no longer bypass the LLM on short assent; instead, a single unambiguous delivered conditional proposal is passed as structured context so the model can act with live authorized tools or reply naturally to casual remarks.
   - `Track::reserve` allows short assent writes on `repl`/`tui`/`desktop` **only** when `offers_before` contains exactly one delivered conditional action proposal. Remote chat surfaces remain fail-closed unless bound by `confirm::transition`.
   - Remote `proposal_status` bypass ignores casual backchannels (`嗯`/`对`/`是的`).
   - `handoff::ungrounded` no longer treats comprehension acknowledgments (`我已经明白了`, `我已经知道`) or trailing questions (`已经改好了吗？`) as ungrounded execution claims.

3. **Compaction reasoning budget & summary verification (`crates/yq-cli/src/agent.rs`, `crates/yq-core/src/compaction.rs`)**:
   - Raises compaction `max_tokens` cap from `window.output.min(900)` (`remaining / 4`, `25s`) to `window.output.min(2048)` (`remaining / 3`, `35s`) so reasoning models with thinking enabled do not starve final summary content.
   - Removes `[1]` synthetic entry numbering from `build_compaction_prompt` and ignores in-range bracketed citation indices `[1..=N]` inside `audit_summary`.
   - Expands `audit_summary` `unsupported_completion` with negation-aware general state-flip completion verbs (`已还清`, `已启用`, `已更换`, `已修复`, etc.) plus unit test coverage.

4. **Observability, redaction, hygiene**:
   - `crates/yq-cli/src/desktop.rs`: redacts secrets on `kind == "memories"` output and adds `"stream_mode":"terminal_replay"` to `info`.
   - `crates/yq-cli/src/budget.rs`: logs a warning when falling back to `32768` tokens due to missing `/models` metadata and `YQ_MODEL_LIMITS`.
   - `crates/yq-cli/src/main.rs`: removes stale `/verbose` from the `cmd_serve_official` startup banner.
   - `crates/yq-life/src/reminders.rs`: logs a distinct warning when a `review` (`channel='both'` + bound remote) local write fails instead of calling `release_claim` (which only matches `delivering`).
   - `crates/yq-core/src/persona/mod.rs`: updates default title to `长期相处的个人伙伴`.
   - `crates/yq-llm/src/client.rs`: removes duplicate `stream.set_nonblocking(false).unwrap()` inside mock HTTP test server.

## Verification Summary (Windows x64 GNU, PG 17.12 + pgvector 0.8.7)

- `cargo --locked fmt -- --check`: exit 0
- `cargo test --locked --workspace --no-fail-fast`: 50 suites, **1,530 passed / 0 failed / 71 ignored** (single transient host-port `10048 AddrInUse` in `yq-llm::mock_waits_for_a_split_request_body` passed immediately on rerun in `0.07s`)
- Real PostgreSQL 17.12 + pgvector 0.8.7 ignored suite: **67 passed / 0 failed / 3 skipped** (skipped: external `dsh`, external `opencode`, long-idle soak test)
- Windows x64 release build (`yunqiagent.exe`): **18,376,704 bytes**, SHA-256 `65ded93427c20f8983297ccaa6bca6a2210233d03879e16e2bdfae5bac199898`
- Real `LongCat-2.6-Flash-Preview` verification: compaction `think=on` accepted **3/3 (100%)**, subtle state-flip hallucinations caught **3/4** (pure subject/object swap remains a known lexical limit), local single-proposal natural confirmation executed `read_file -> backup_file -> write_file` cleanly.

## Known Remaining External Gates

- Full 24h gap-free resident soak (RC3/RC3a runs still in progress).
- Native Linux build (build host has only `x86_64-pc-windows-gnu` without WSL/Docker/zig) and real 4 GiB cgroup stress test.
- Real QQ / Feishu / Telegram platform end-to-end verification and multi-day external CLI executor tests.
