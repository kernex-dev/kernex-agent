# kx serve — Setup Guide

Deploy `kx serve` as a headless AI agent API on your own machine or VPS.
No build step required — pull the pre-built image from GHCR.

---

## What You Get

- A running HTTP API that accepts agent jobs
- 16 pre-loaded skills (developer, security, architecture, GEO, UX, reviewer personas)
- 4 pre-loaded workflows (PR review, feature design, security audit, GEO audit)
- Bearer token auth, TLS (VPS path), and structured JSON responses

---

## Pulling the Image from GHCR

The image is published publicly at `ghcr.io/kernex-dev/kernex-agent`, tagged per release
(`0.12.0`, `0.12`, `latest`). The compose files pin the release they shipped with. No authentication
is required to pull it. If you receive a 401 or 403, check that:

1. The package visibility is set to **Public** at
   `github.com/orgs/kernex-dev/packages/container/kernex-agent/settings`
2. If your org restricts public package creation, the org owner must enable it at
   `github.com/organizations/<org>/settings/member_privileges`

---

## Prerequisites

- Docker + Docker Compose v2
- An API key from Anthropic, OpenAI, Gemini, OpenRouter, Groq, Mistral, DeepSeek,
  Fireworks or xAI, or an Ollama server the container can reach
- For VPS path: a domain with an A record pointing to your server

> **Providers in the image:** the image runs the API providers and Ollama. It does not
> include the Claude or OpenCode CLI, so `claude-code` and `opencode` do not run in it. Use a
> scoped API key that you can rotate on its own; [Provider Options](#provider-options) lists
> them and how kx picks one.

---

## Path A: Mac Mini or Local Server (No TLS)

Best for: running kx on your home network or Mac Mini and calling it from your own tools.

### 1. Get the files

```bash
curl -O https://raw.githubusercontent.com/kernex-dev/kernex-agent/main/deploy/docker-compose.local.yml
curl -O https://raw.githubusercontent.com/kernex-dev/kernex-agent/main/deploy/.env.example
cp .env.example .env
```

### 2. Configure .env

Open `.env` and set:

```bash
# Required: strong random token for API auth
KERNEX_AUTH_TOKEN=<output of: openssl rand -hex 32>

# Required: one provider's key (kx picks the provider from it)
ANTHROPIC_API_KEY=sk-ant-...
# Optional: name the provider when more than one key is set
# KERNEX_PROVIDER=anthropic
```

Leave `DOMAIN` and `ACME_EMAIL` blank (not used for local).

### 3. Start

```bash
docker compose -f docker-compose.local.yml up -d
```

On first start, the container bootstraps the default skills and workflows into
the `kx_data` volume. Subsequent restarts skip this and use the persisted state.

### 4. Verify

```bash
curl http://localhost:8080/health
# {"status":"ok","version":"0.12.0","jobs":{"queued":0,"running":0,"done":0,"flagged":0,"failed":0,"total":0},"last_job_completed_at":null,"stale_after_secs":900,"flags":[]}
```

---

## Path B: VPS with Domain and TLS

Best for: running kx as a persistent API endpoint accessible from anywhere.

> **Note for VPS servers already running Traefik (or another reverse proxy):**
> This compose file includes Caddy, which binds to ports 80 and 443. If those ports are
> already in use, the container will fail to start. Use `docker-compose.traefik.yml` instead,
> which binds kx to a local port only and expects Traefik to route traffic to it.

### 1. Point DNS

Add an A record: `api.yourdomain.com` → your VPS IP.
Wait for propagation before continuing.

### 2. Get the files

```bash
mkdir kx-server && cd kx-server

curl -O https://raw.githubusercontent.com/kernex-dev/kernex-agent/main/deploy/docker-compose.vps.yml
curl -O https://raw.githubusercontent.com/kernex-dev/kernex-agent/main/deploy/Caddyfile
curl -O https://raw.githubusercontent.com/kernex-dev/kernex-agent/main/deploy/Dockerfile.caddy
curl -O https://raw.githubusercontent.com/kernex-dev/kernex-agent/main/deploy/.env.example
cp .env.example .env
```

### 3. Configure .env

```bash
KERNEX_AUTH_TOKEN=<output of: openssl rand -hex 32>
ANTHROPIC_API_KEY=sk-ant-...        # or another provider's key
DOMAIN=api.yourdomain.com
ACME_EMAIL=admin@yourdomain.com
```

### 4. Open firewall ports

```bash
ufw allow 80
ufw allow 443
```

### 5. Start

```bash
docker compose -f docker-compose.vps.yml up -d
```

Caddy obtains a TLS certificate automatically on first start.

### 6. Verify

```bash
curl https://api.yourdomain.com/health
# {"status":"ok","version":"0.12.0","jobs":{"queued":0,"running":0,"done":0,"flagged":0,"failed":0,"total":0},"last_job_completed_at":null,"stale_after_secs":900,"flags":[]}
```

---

## Running Your First Job

Replace `<token>` with your `KERNEX_AUTH_TOKEN`.

### One-shot task

```bash
curl -s -X POST https://api.yourdomain.com/run \
  -H "Authorization: Bearer <token>" \
  -H "Content-Type: application/json" \
  -d '{
    "message": "Review this Express handler for SQL injection: app.get(\"/user\", (req, res) => { db.query(\"SELECT * FROM users WHERE id = \" + req.query.id) })",
    "skills": ["security-engineer"]
  }' | jq .
```

### Run a workflow

```bash
curl -s -X POST https://api.yourdomain.com/run \
  -H "Authorization: Bearer <token>" \
  -H "Content-Type: application/json" \
  -d '{
    "message": "Add user authentication with JWT to our Express API",
    "workflow": "feature-design"
  }' | jq .
```

Response includes a `job_id`. Poll for results:

```bash
curl -s https://api.yourdomain.com/jobs/<job_id> \
  -H "Authorization: Bearer <token>" | jq .
```

Status values: `queued` → `running` → `done` | `failed` | `flagged`

### List all jobs

```bash
curl -s https://api.yourdomain.com/jobs \
  -H "Authorization: Bearer <token>" | jq .
```

---

## Webhooks

Trigger a job from an external system (GitHub Actions, CI pipelines, etc.):

Every webhook event needs its own secret. Set one per event in `.env`; the event name is upper-cased and its dashes become underscores:

```bash
KERNEX_WEBHOOK_SECRET_PR_REVIEW=<strong-random-secret>
```

The caller signs the request body with that secret and sends the result in `X-Hub-Signature-256` (same format as GitHub webhooks), along with the bearer token:

```bash
export KERNEX_WEBHOOK_SECRET_PR_REVIEW='<the same secret the server has>'
BODY='{"message": "PR #42: add user auth endpoint"}'
SIG=$(printf '%s' "$BODY" | openssl dgst -sha256 -hmac "$KERNEX_WEBHOOK_SECRET_PR_REVIEW" | awk '{print $NF}')
curl -s -X POST https://api.yourdomain.com/webhook/pr-review \
  -H "Authorization: Bearer <token>" \
  -H "X-Hub-Signature-256: sha256=$SIG" \
  -H "Content-Type: application/json" \
  -d "$BODY"
```

Both are always required. An event with no secret set is answered with 503, and a request without a valid signature with 401. The webhook queues the message as a job; it does not start the workflow of the same name.

---

## Available Workflows

| Workflow | What It Does |
|---|---|
| `pr-review` | Code quality + security review + readiness gate |
| `feature-design` | Architecture + implementation plan + API tests |
| `security-audit` | Vulnerability scan + hardened CI pipeline |
| `geo-audit` | GEO score + Schema.org generation + validation |

---

## Available Skills

| Skill | Role |
|---|---|
| `senior-developer` | Code review, implementation planning |
| `backend-architect` | API design, data models |
| `security-engineer` | Vulnerability audits, OWASP analysis |
| `api-tester` | Test case generation |
| `devops-automator` | CI/CD pipelines, Dockerfiles |
| `agents-orchestrator` | Multi-step task coordination |
| `reality-checker` | Validation gate — verifies claims against evidence |
| `uxui-evaluator` | UX/UI audit against 168 principles |
| `interface-auditor` | Antipattern detection, severity scoring |
| `geo-auditor` | GEO readiness scoring, AI crawler audit |
| `geo-schema-generator` | Schema.org JSON-LD generation |
| `workflow-runner` | Structured multi-skill orchestration |
| `enterprise-buyer-reviewer` | Procurement buyer evaluation |
| `developer-dx-reviewer` | Developer experience review |
| `security-skeptic-reviewer` | Security-first engineering review |
| `non-technical-stakeholder` | Plain-language business review |

---

## Workflows vs Pipelines: Steps vs Phases

kx has two distinct multi-agent execution models. They use different TOML constructs and
different CLI entry points.

### Workflows (`[[steps]]`) — HTTP API mode

Used with `kx serve`. Triggered via `POST /run` with `"workflow": "name"`.
Defined in `.toml` files under `/home/kx/.kx/workflows/`.

```toml
name = "pr-review"
description = "..."

[[steps]]
id = "code-review"
skill = "senior-developer"
input = "Review this PR: {input}"
mode = "evaluate"

[[steps]]
id = "readiness-gate"
skill = "reality-checker"
input = "Based on: {code-review.output}"
depends_on = ["code-review"]
```

Key fields: `id`, `skill`, `input`, `mode`, `depends_on` (checked only: it must name earlier steps and does not change the order).
Steps run one at a time, in file order; `depends_on` may only name a step defined earlier.

### Pipelines (`[[phases]]`) — CLI mode

Used with `kx pipeline run <topology>`. Defined in `TOPOLOGY.toml` files under
`~/.kx/projects/<project>/topologies/<name>/`.

```toml
[topology]
name = "my-eval"
description = "..."
version = 1

[[phases]]
name = "scout"
agent = "scout"
phase_type = "standard"
model_tier = "complex"
max_turns = 20

[[phases]]
name = "save"
agent = "save"
phase_type = "standard"
model_tier = "fast"
max_turns = 10
```

Key fields: `name` and `agent`. kx also parses `phase_type`, `model_tier` and `max_turns`; its runner acts on `phase_type = "corrective-loop"` and ignores the other two. Phases always run
sequentially. Each phase maps to an agent defined in the topology's `agents/` directory
(e.g., `agents/scout.md`, `agents/save.md`).

| | Workflows | Pipelines |
|---|---|---|
| Construct | `[[steps]]` | `[[phases]]` |
| Entry point | `POST /run` (kx serve) | `kx pipeline run <topology>` |
| Agent type | skills | named agents (md files) |
| Ordering | sequential, in file order | sequential |
| Output chaining | `{step-id.output}` | agent reads prior output from context |

---

## Customizing Skills and Workflows

### Add or edit a skill

Skills are stored in the `kx_data` Docker volume at `/home/kx/.kx/skills/`.

To add a custom skill:

```bash
# Copy a SKILL.md into the running container
docker cp my-skill.md kx:/home/kx/.kx/skills/my-skill/SKILL.md
```

To mount a local skills directory instead:

1. Stop the container
2. Uncomment the skills bind mount in your compose file
3. Point `source:` at your local directory
4. Restart

### Add a workflow

Same pattern — copy a `.toml` file into `/home/kx/.kx/workflows/`:

```bash
docker cp my-workflow.toml kx:/home/kx/.kx/workflows/
```

---

## Tool profile

Jobs run with read-only tools by default: they can read and search files, and
cannot run commands, write files or reach the network. That is the safe setting
for jobs whose input you do not fully control, such as webhook payloads or
content under review.

Workflows that fetch pages or run commands (the bundled GEO audit, pipelines
that call `psql`) need every tool. Add this to `.env` and restart:

```bash
KX_SERVE_TOOLS=full
```

With `full`, a job can do anything the container can, including reading the
provider credentials. Use it only where you control the input of every job.

---

## Updating

The compose files run a pinned release, so nothing changes until you ask for it.
Set the release you want in `.env`, then pull and restart:

```bash
# .env
KX_VERSION=0.12.0
```

```bash
docker compose -f docker-compose.local.yml pull
docker compose -f docker-compose.local.yml up -d
```

The data volume persists across updates. Skills and workflows are not overwritten
on subsequent starts (the `.initialized` marker prevents re-bootstrapping).

To reset to image defaults:

```bash
docker compose -f docker-compose.local.yml down
docker volume rm kx_data
docker compose -f docker-compose.local.yml up -d
```

---

## Pipeline Save Agents and DATABASE_URL

When running `kx pipeline run <topology>`, the save phase of each pipeline can write results
directly to PostgreSQL using the `psql` CLI. This requires `DATABASE_URL` to be set in the
container's environment.

### Setting DATABASE_URL

Add it to your `.env` file or compose service env:

```bash
DATABASE_URL=postgresql://<user>:<password>@<host>:5432/<dbname>
```

If running the kx container on a Docker network alongside PostgreSQL (e.g., a `postgres` service), the host
is the container name:

```bash
DATABASE_URL=postgresql://app:<password>@postgres:5432/app
```

The `postgresql-client` package must be installed in the container for `psql` to be available.
The base `ghcr.io/kernex-dev/kernex-agent` image does not include it. If your save agents use
`psql "$DATABASE_URL" -c "..."`, extend the image:

```dockerfile
FROM ghcr.io/kernex-dev/kernex-agent:0.12.0
USER root
RUN apt-get update && apt-get install -y --no-install-recommends postgresql-client \
    && rm -rf /var/lib/apt/lists/*
USER kx
# Do NOT override ENTRYPOINT or CMD — inherit from base image.
# Clearing ENTRYPOINT will cause Docker to exec the CMD args as a bare binary,
# which breaks kx serve startup.
```

### Save agent example

The phase goes in `TOPOLOGY.toml`:

```toml
[[phases]]
name = "save"
agent = "save"
model_tier = "fast"
max_turns = 5
```

Its prompt goes in `agents/save.md` beside that file:

```markdown
You receive scored leads as JSON. For each lead, insert a row into mission_control.leads
using: psql "$DATABASE_URL" -c "INSERT INTO mission_control.leads ..."
Only use columns that exist in the schema. Store additional fields in the notes JSONB column.
```

### mission_control.leads schema reference

| Column | Type | Notes |
|--------|------|-------|
| `brand` | text | Brand name |
| `company` | text | Business name |
| `contact_email` | text | Extracted email |
| `score` | integer | 0-100 lead score |
| `status` | text | `qualified`, `warm`, `cold` |
| `industry` | text | Business category |
| `source_url` | text | Origin URL |
| `notes` | jsonb | Extra fields: `website`, `city`, `state`, `scorer`, etc. |
| `created_at` | timestamptz | Auto-set |

---

## Provider Options

Without `KERNEX_PROVIDER`, kx uses the first provider in this table whose key is set,
then an Ollama server that answers at `OLLAMA_HOST`, and logs which one it picked. Set
`KERNEX_PROVIDER` when more than one key is in `.env`. `KERNEX_API_KEY` works for any
provider, but only with `KERNEX_PROVIDER` set.

| Provider | `KERNEX_PROVIDER` value | Env var needed |
|---|---|---|
| Anthropic API | `anthropic` | `ANTHROPIC_API_KEY` |
| OpenAI | `openai` | `OPENAI_API_KEY` |
| Gemini | `gemini` | `GEMINI_API_KEY` |
| OpenRouter | `openrouter` | `OPENROUTER_API_KEY` |
| Groq | `groq` | `GROQ_API_KEY` |
| Mistral | `mistral` | `MISTRAL_API_KEY` |
| DeepSeek | `deepseek` | `DEEPSEEK_API_KEY` |
| Fireworks | `fireworks` | `FIREWORKS_API_KEY` |
| xAI | `xai` | `XAI_API_KEY` |
| Ollama | `ollama` | none; `OLLAMA_HOST` (for example `host.docker.internal:11434`; on Linux, also add `extra_hosts: ["host.docker.internal:host-gateway"]` to the kx service) |

`claude-code` and `opencode` need their CLI, which the image does not include.
