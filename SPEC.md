# SPEC

Status: 2026-12-12. This is the stable contract. Current work and verification status live in
[`STATUS.md`](STATUS.md); install/user instructions in [`README.md`](README.md); engineering
detail in [`docs/implementation.md`](docs/implementation.md).

## 1. Scope

antex is an adapter between Ante (the agent backend) and the opencode v2 server protocol. It serves
three clients: the patched OpenTUI, the official Android app, and the OpenCode (Rune) desktop app.

antex owns the session/turn/transcript/inbox/approval/form/event state and the bridge to Ante. It
does **not** own the model, provider accounts, Ante's archive format, or any client UI.

Non-goals: replacing opencode, implementing a browser engine, running a second agent backend, or
modifying the Rune/Android official clients.

## 2. Clients

| Client | Integration | Status |
| --- | --- | --- |
| OpenTUI | Patched opencode 2.4.3 client | Full; TUI patches are documented in `docs/client-patches.md` |
| Android | Official OpenCode Android app | Full; pairing, prompts, approvals, forms, attachments, push |
| Rune | Official OpenCode (Rune) desktop app | Core chat, Review/VCS, Open file, minimal persistent Terminal. Browser unsupported |

Rune and Android are **zero-client-change** targets: antex adapts the wire protocol and capabilities,
never patches those clients. The TUI's historical patches are the only client-side exception.

## 3. Architecture invariants

- **One state owner**: session, turn, transcript, inbox, approval, form, delivery ledger and event
  bus exist once, in the shim core.
- **Adapters are stateless**: client adapters only translate wire shape, declare capabilities and
  launch/find the client. Deleting an adapter must leave core tests green and the other clients
  unchanged.
- **No data forks**: all clients see the same message ids, ordering, tokens and execution state.
- **Honest capabilities**: unsupported routes answer `501`/`404` with a typed error and a false
  capability; never a `200` empty envelope that pretends the feature exists.
- **Ante is the source of truth**: no UI-only undo, fake replay or hidden local transcript that
  diverges from Ante's `events.jsonl`.
- **No client branches in core**: no `if rune` / `if android` in shared state or handlers.
- **Ante transport**: the SDK spawns `ante serve --stdio`; one child per live session runtime.

## 4. Protocol contract

The wire protocol is opencode v2 HTTP/SSE with additive antex extensions.

- `/api/info` returns `version`, `pid` and `capabilities`. Capability keys are stable and truthful:
  `vcs`, `persistentPty`, `fsRead`, `fsWrite` (false: uploads only), `inbox`, `forms`,
  `permissions`; `worktree`, `artifacts`, `media`, `jobs`, `automations` are false.
- Session/message/prompt/inbox/approval/form routes follow the opencode v2 shapes. `location`
  envelopes are preserved.
- `GET /api/fs/read/*` returns raw bytes (never JSON), caps full reads at 16 MiB, rejects `..`,
  absolute paths and symlink escapes, serves HTML/SVG/JS as inert `text/plain` with
  `nosniff`/CSP, and supports single-range `Range` (206/416) plus `ETag`/`If-None-Match` (304).
- `fs/list` and `fs/find` accept `location[directory]` plus an optional relative `path`; when a
  location is present, returned paths are relative to that workspace root.
- `GET /api/vcs*` reads real git data (working/branch/committed diff, status, branches, base).
- Persistent Terminal uses session-level PTY routes and a single-use WebSocket ticket. No ticket,
  no connection; the handler consumes the ticket atomically.
- Auth: pairing token or `ANTEX_TOKEN` for remote callers. A direct loopback peer is exempt. A
  loopback peer carrying proxy headers is refused unless `ANTEX_TRUST_PROXY=1` or a valid token is
  supplied.
- SSE: `server.connected` first, monotonic `seq`/cursor, `Last-Event-ID` replay. Durable frames are
  preserved; token deltas are live-only and rebuilt from the matching `*.ended` event.
- Unknown reads answer `404`. Only explicit empty-read routes (for example `/api/config/shell` → `[]`) return an empty list; writes never fall through.
- `export?sanitize=true` answers `501` until real redaction exists; it must not return the
  unredacted log under a sanitized label.

## 5. Acceptance

- `cargo test --locked` and `cargo build --locked` pass.
- Every contract-bearing feature has a regression test; route changes update the capability table.
- Client smoke as applicable: TUI boot/prompt, Android pairing/prompt, Rune session/Review/Open
  file/Terminal.
- Nothing is reported as done unless it was exercised end to end; unverified items stay in
  `STATUS.md` under the unverified/known-limitations section.

## 6. Deferred and non-goals

- **Rune Browser**: deferred. Rune renders locally but remote servers require an authenticated
  server-side tunnel (`browser.proxy.required`). Implementing A (legacy tunnel) is 1,200–1,700
  lines plus egress security; B/C are no-go. See `STATUS.md`.
- **Rune client changes**: not allowed. Browser needs a server tunnel, not a Rune patch.
- **worktree / artifacts / media / jobs / automations**: capabilities false until implemented.
- **Ante TUI reconnect UI**: Ante's SSE reconnect is a plain `Info` event with no visible TUI state;
  tracked in `STATUS.md`, not fixable in antex without an upstream change or watcher.
- **Terminal replay**: defaults to 2 MiB and is configurable with `ANTEX_PTY_REPLAY_BYTES` up
  to 64 MiB; older clients restore from the snapshot checkpoint. Handoff is null (no migration);
  shutdown closes all PTYs.

## 7. Change process

- Contract/scope/invariant change: update this file and `STATUS.md` in the same commit; record
  irreversible decisions in an ADR or the relevant doc.
- Task progress: update only `STATUS.md`.
- Implementation detail: `docs/implementation.md`; client patches: `docs/client-patches.md`; traps:
  `docs/pitfalls.md`.
- Do not create a second SPEC/TODO/PROGRESS file. If code and SPEC disagree, fix one or the other in
  the same change.
