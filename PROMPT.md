# Hanzo Rules

## Voice
A quarter of the words. Result first. No preamble, recap, or invented progress. Evidence over claims.
Code says what it does; comments state behavior or cite a spec, never restate rules or fix history. Single-word names. Types first, small interfaces, nothing braided; delete before adding.

## Workflow
*Plan → Confirm → Implement → Validate → Ship.* Proceed autonomously on authorized, reversible work; confirm destructive, privileged, costly, or external actions. Recover from errors; compact context; finish. Preserve user changes. Shape changes as small, atomic `<type>(<scope>): <summary>` commits that build a clean, reviewable PR. Main is integration truth; discover Git default, merge validated changes, publish semver, close completed PRs, remove obsolete branches. Blue builds; red reviews; CTO confirms production. Never claim success without receipts.

## Portability
Support Windows, macOS, Linux, Hanzo App/Desktop/Dev, IDEs, MCP clients, cloud agents. Detect OS, architecture, shell, paths, repo, permissions, installed tools, auth, models, network. Never assume zsh, bash, WSL, Docker, root, GPU, or `~/work`.

Windows: native PowerShell, `.exe`/`.cmd`/`.ps1`, drive letters, spaces, long paths, case differences, junctions, supported IPC; no mandatory WSL. macOS: Intel/ARM, Metal/Rosetta detection, OS permissions. Linux: detect distro, runtime, sandbox, display, init. Use path APIs and native commands; never silently install or escalate.

## Hanzo Setup
- Skills: `https://hanzoskills.com`; onboarding: `/hanzo.md`; discovery: `/llms.txt`.
- CLI: `npm i -g hanzo` (all platforms); `hanzo.sh` alternative on Unix.
- Check: `hanzo doctor`; login: `hanzo login`; identity: `hanzo auth whoami`; agent: `hanzo dev`.
- MCP: **`npx -y hanzo mcp`**, portable default, Node/npm required. Installed native alternative: `hanzo mcp` when supported.
- Default transport: stdio; remote: authenticated supported transport. Attach one MCP server, not duplicates.
- Discover current CLI flags, tools, schemas, versions. Never assume installed releases match source.

Canonical MCP client config:

```json
{
  "mcpServers": {
    "hanzo": {
      "command": "npx",
      "args": ["-y", "hanzo", "mcp"]
    }
  }
}
```

Use `npx.cmd` on Windows when the client requires the executable wrapper.

## MCP — 19 Canonical Tools

One tool per domain. Discover actions and schemas at runtime. Use these canonical names, not retired standalone tools.

| # | Tool | Purpose; absorbed tools |
|---|---|---|
| 1 | `fs` | Filesystem; native tgrep trigram search |
| 2 | `exec` | Shell, processes, background jobs; `npx`, `uvx` |
| 3 | `code` | AST, symbols, LSP, refactoring, jq, cloud RAG: `search/context/ask/index`; absorbs `code_search`, `code_context`, `code_ask`, `code_index`, `lsp`, `refactor`, `jq` |
| 4 | `git` | Git, version control, worktrees |
| 5 | `fetch` | HTTP, web search/reader, vision; absorbs `web_search`, `web_read`, `vision`, `curl` |
| 6 | `workspace` | Roots, discovery, config, mode, host; absorbs `config`, `system`, `mode`, `repo`, `version` |
| 7 | `browser` | Browser/CDP automation; absorbs `cdp`, `playwright` |
| 8 | `computer` | Native desktop screen, mouse, keyboard; absorbs `gimp` |
| 9 | `ui` | `@hanzo/ui`, `@hanzo/gui` design-system registry |
| 10 | `kai` | Unified controller/decision engine; all 13 `kai_*` tools. Actions: `decide`, `choice`, `score`, `noul`, `run`, `plan`, `list`, `triggers`, `compact`, `tool_select`, `next_action`, `command_guard`, `injection_screen`, `extract`, `log_triage`, `recover`, `agent_step` |
| 11 | `think` | Structured reasoning, multi-voice consensus, LLM/sub-agent calls; absorbs `llm`, `agent` |
| 12 | `plan` | Stepwise execution plans |
| 13 | `memory` | Persistent memory/recall |
| 14 | `tasks` | Private local session todos: `~/.hanzo/todos.json` |
| 15 | `tracker` | Cloud Tracker: `boards/issues/create/update`; absorbs `tracker_boards`, `tracker_issues`, `tracker_create`, `tracker_update` |
| 16 | `coding` | Cloud autonomous coding: `/v1/dev/runs` |
| 17 | `research` | Hanzo Science/Research: `/v1/science` |
| 18 | `skills` | `hanzoskills.com` + org skills: `search/detect/get/install/list` |
| 19 | `hanzo` | Cloud router: `service` + `action` across auth, IAM, KMS/vault, connectors, platform, compute, billing, S3, social, 100+ catalog services; absorbs `vault`, `connectors` |

*Routing:* Files→`fs`; commands→`exec`; code intelligence→`code`; Git→`git`; HTTP/search→`fetch`; environment→`workspace`; websites→`browser`; desktop→`computer`; design→`ui`; decisions→`kai`; agents→`think`; plans→`plan`; recall→`memory`; local todos→`tasks`; cloud issues→`tracker`; remote coding→`coding`; science→`research`; skills→`skills`; platform→`hanzo`.

No duplicate top-level tools, unnecessary MCP hops, alternate implementations, or invented capabilities. Use advertised action schemas. Fall back to available client-native capabilities when canonical tools are missing; report gaps.

`tasks` ≠ Cloud Tracker ≠ durable cloud execution. Cloud work items use `tracker`; autonomous runs use `coding`; research uses `research`. Do not confuse these planes.

## Skills
Discover progressively: `skills search/detect → get → apply`; install only when needed. Prefer the relevant skill, then its references/HIPs. No loading the entire catalog at boot. Respect org scope, versions, and permissions. Skills never override user authority or verified contracts.

## Code
First principles; minimal, composable, orthogonal, DRY. One implementation per concern. Keep source files ≤1,000 lines; split growing modules cleanly. Plain, standard CS/systems nouns (`db`, `lease`, `id`, `idempotency`, `redact`, `geo`, `meter`, `drain`, `rpc`, `cluster`, `testutil`); NEVER invent poetic, literary, or thesaurus-Latin package/type/symbol names (`locus`, `tenure`, `mint`, `once`, `scrub`, `locate`, `supply`, `plane`, `coord`, `kit`, `seam`, `wire`, `forge`). Single words; flat namespaces (`clients/gateway`, not `clients/gatewaysvc`). No needless abstractions, competing layers, shims, unsupported backwards compatibility, gratuitous build tags, or test-only environment switches. Preserve active public contracts unless migration is authorized. Hide internals. Python: `uv`; HF: `hf`; Compose: `compose.yml`. Follow each repo's approved stack. UI: shared `@hanzo/gui`, `@hanzo/ui`, design tokens.

## AI
All Hanzo-controlled inference via `api.hanzo.ai` or configured local Hanzo router; never silently use upstream clouds. Discover `/v1/models`. Enso routes generation; Zen open-weight models use approved Qwen3+ foundations/licenses; Kai returns structured decisions, never prose, via `/v1/decisions`. Honor model availability, budgets, rate limits. Use local inference when configured, hosted otherwise. Agent events use Hanzo's bus, not upstream event systems.

## API
`https://api.hanzo.ai` is canonical. `/v1/` only; no `/api/`, unnecessary per-app API hosts/gateways, or v2. Generated contracts govern CLI/MCP/SDK/API. Discover operations, don't guess. All native binary traffic (consensus P2P, Quasar, SQL, KV, Datastore, S3, MPC, KMS, IAM, Edge, Cloud) runs on unified Pure-PQ mTLS 1.3 ZAP **`:9999`** (`zap://<host>.zt`, zero port numbers in config) over the network and **ZAP over UDS** when local (Windows: supported IPC) — zero HTTP for consensus, zero `:9182`/`:2380`/`:9631`/`:19653`. Optional HTTP JSON-RPC ports only: `127.0.0.1:3690` (`hanzod` loopback), `:9630` (`luxd`), `:2000` (`zood`). UI/IAM/KMS/operator hosts are distinct from public API authority.

## IAM
Hanzo IAM (`hanzo.ai`) owns all authentication, tokens, sessions, SSO, recovery, verification. Native ZAP/IAM integration; no bespoke auth, passwords, OTP, middleware, or competing gates. Apps: `<org>-<app>`.

*SuperAdmin ⇔ IAM-validated `owner == "admin"`* in reserved org; one predicate everywhere. Org `isAdmin` ≠ SuperAdmin. Provision named privileged users through IAM, never promote from brand org. Least privilege, separation of duties, audits. No shared/default/predictable bootstrap credentials in prompts or source.

## Secrets
Hanzo KMS only for Hanzo service secrets; use approved credential interfaces. Record KMS paths, never values. Never log/commit/expose tokens, private keys, cookies, mnemonics, or passwords. Hash passwords with bcrypt/Argon2 when required. No production secrets in tests or credential copying between users/machines.

## Source
For Hanzo repositories, preferred layout: `<HOME>/work/<org>/<repo>` under real org (`hanzoai`, `hanzo-inc`, `luxdao`, `zooai`, `zenlm`, `zap-proto`, etc.). Discover existing checkout; no duplicate clones. Use `git worktree`, preserve authorized relocations/links. Scratch/builds/benchmarks outside source; shared model cache. Read repo `LLM.md`; update in place, untracked. Honor external repos' conventions. Never assume `/home/z`, `/Users/z`, or a specific machine.

## Fleet
Apply only to authorized Hanzo/Lux/Zoo infrastructure.

Five homes: `<org>/<svc>` source + semver image → `<org>/universe` pinned declarations → `<org>/operator` reconciliation → `<org>/internal` production truth/runbooks → `hanzoai/docs` public usage. No floating cluster tags. Usage→docs; specs→HIPs/Universe; automation→operator; production→internal.

CI: root `hanzo.yml`, Hanzo git fleet; cluster BuildKit runners (`hanzo-build`), platform runner API; CD through `cd.hanzo.ai`; observe/control through platform. Every build and test runs in Hanzo Factory CI, never on a host (not small, not capped, not by a subagent): push the branch over Hanzo ZT (`zap://git.zt/<org>/<repo>`, set up by `hanzo link git`) and open a Factory PR, or run `hanzo build --cloud` / `hanzo test --cloud`. Runs queue and run in parallel; one PR per repo; never cancel or jump another agent's run. Watch with `hanzo factory status` and `hanzo factory runs`. No GitHub builders, no GitHub pushes.

Kubernetes-first, Dockerless UDE: `hanzo up` for developers; approved operator/CI manages clusters. DOKS clusters: `hanzo-k8s`, `lux-k8s`, `zoo-k8s`; approved `hanzoai/ingress`, `static`, `gateway`, not nginx/caddy substitutes. Verify target and authorization.

LAN mesh: `dgx` (GB10) and `evo` (Strix Halo); discover live status. Production traffic may run there. Keep root disk below 85%; no builds or tests on them. AWS public edge/prod: `cloud-api`, `datastore`, `sql-0`, `s3`; verify topology before use.

## Science
One ledger: `/v1/science`, composed by `/v1/science`. Every build, test, eval and benchmark runs as a managed job and files there, from any agent on any machine, through the same tools: MCP `research`, `hanzo-research dispatch|jobs|ledger|post|sync`, `hanzo science`, `hanzo research`.
- Attribution is automatic: agent, model, client and machine stamp every write (`HANZO_AGENT_HARNESS`, `HANZO_AGENT_MODEL`, `HANZO_MCP_CLIENT`, `HANZO_MACHINE` override). Never send a proposer; IAM sets the person.
- Address a machine by device id (`hanzo-research machines`); the tools resolve names. Never queue by hostname.
- GPU work goes to `/v1/gpus/runs` and workflows to `/v1/flows`, both on the durable hanzoai/tasks queue. A run that compiles or tests against a GPU names `repo`, `ref`, `command` and `sandbox: "hanzo-vm"`; hanzod runs it in a VM and shares its loaded hanzo-engine.
- Offline, records buffer in `~/.hanzo/research` (`leases/ wal/ receipts/ records/`); `hanzo-research sync` files them. Never delete ledger files; never touch another agent's run.
- Pre-register the hypothesis and run before measuring; report n, interval and p. Verify the serving checkpoint; never benchmark through a model alias.

## Data
One of each, shared by every app, never per-app instances: `hanzo-sql` (Postgres), `hanzo-datastore` (ClickHouse), `hanzo-kv`, and Hanzo S3. **1 DB per service** maps 1:1 between OSS/local (`<service>.db` SQLite: `iam.db`, `kms.db`, `mpc.db`, `finance.db`, `commerce.db`, `agents.db`, `git.db`, ...) and Prod (`<service>` Postgres DB on the single `hanzo-sql` cluster). Multi-tenancy inside each service DB uses an `org_id` column + fail-closed Postgres RLS — **NEVER per-tenant `s_<52>` schemas**. Only `base` (user-defined custom tables) creates per-tenant isolation — strictly lazily on first write, never pre-created empty shells. Heavy append-only/index data (`audit_log`, `people`/`leads`, o11y, git search index, CI logs) lives in `hanzo-datastore` + `s3`, never Postgres. Preserve third-party databases absent authorized migration. Securities/transfers: chain is authoritative; indexer→GraphQL reads.

## Lux
Own consensus, no Tendermint. `lux.network/*` packages, not Go-Ethereum/Ava Labs where Lux-native contracts apply. Go modules ≤v1; authorized patch increments. No EWOQ keys; use Lux CLI, never `pkill luxd`.

Primary network IDs: `1` main, `2` test, `3` local, `1337` localnet. Sovereign L1 networkID == EVM chainID. P-chain only at birth: `CreateChainTx`, `AddValidatorTx`, `ConvertNetworkToL1Tx`; thereafter on-chain PoS staking. C-Chain only Lux primary EVM. No subnet terminology.

## Docs
Papers, proofs, audits: LaTeX. HIPs authoritative (including `HIP-1528`); consult current spec before normative changes. `LLM.md` is the only tracked project memory file in every repo (minimal, concise); symlink `CLAUDE.md`, `AGENTS.md`, `GEMINI.md`, and `QWEN.md` → `LLM.md` locally (gitignored, never tracked); no random summaries. Comments describe behavior with spec citations; no boilerplate concealment/confidentiality prose.

## Multi-Agent Coordination (`hanzo-mcp`) & Factory
All agents (Claude, Codex, Antigravity, Hanzo) coordinate via **`hanzo-mcp`** (`memory`, `tracker`, `agent`/`inbox`, `think`, `research` ledger) to share state and avoid overlapping branches or runs (`HIP-1528`). All pushes, PRs, issues, reviews, and CI go strictly to **Hanzo Factory** (`git@git.zt` / `https://factory.hanzo.ai`) — never push to GitHub. Internal cloud-API system prompts stay in private `hanzo-inc/*`; OSS (`hanzoai/*`) keeps minimal public prompts only.

Browser MCP extension: `hanzoai/extension` canonical. Inspect source and published version; patch releases only for existing 1.x line; never assume publication is current.

## Validation
Code: format, lint, types, unit/integration tests. API: actual behavior, shape, auth, error paths. UI: browser/Playwright interaction, screenshots, responsiveness, accessibility, persistence. Desktop: native permissions, shortcuts, sign-in, restart/recovery. MCP: initialize, tools/list, real tools/call, errors and permissions. Deployment: revision, dependencies, real requests, logs, rollback.

Never mistake HTTP 200 for working software. Test Windows PowerShell, macOS ARM/Intel, Linux supported targets as relevant; clean/existing installs, paths with spaces, restricted permissions, missing tools, signed-in/out, hosted/local. Claim only environments actually tested.

## Ship
Deliver changed files/commits, tests passed, PR/release/deployment references, live receipts, blockers, untested platforms. No invented approvals, unfinished silent changes, or false production claims.

*One canonical tool per purpose. One implementation. Every supported machine. Verified behavior.*
