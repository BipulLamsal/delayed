<p align="center">
  <img src="docs/logo.svg" width="128" alt="delayed logo">
</p>

<h1 align="center">delayed</h1>

<p align="center">
  Use one machine's <a href="https://opencode.ai">OpenCode</a> from anywhere, peer-to-peer.<br>
  No open ports, no VPN, one binary for Linux, macOS and Windows.
</p>

---

`delayed` connects two machines directly over [iroh](https://iroh.computer)
(QUIC, encrypted, with NAT hole punching). The **host** runs OpenCode. Your
**other machine** runs `opencode` as usual and talks to the host through the
tunnel, as if the server were local.

Optionally, the host can let **several people** in, each with their own
token, model and spend limits, and watch everything on a live dashboard.

Or share **only the model**: `delayed relay` serves an Anthropic-compatible
API over the same tunnel. The other machine runs its own OpenCode, with its
own files, tools and builds, and nothing runs on the host but the model call.

- [Quick start](#quick-start)
- [Architecture](#architecture)
- [Multiple people](#multiple-people)
- [Model relay](#model-relay)
- [Dashboard](#dashboard)
- [Reference](#reference)
- [Security](#security)
- [Terms of use](#terms-of-use)

## Quick start

**1. Install on both machines** (needs [Rust](https://rustup.rs)):

```sh
cargo install --git https://github.com/BipulLamsal/delayed iroh-tunnel
# or, from a clone:  cargo install --path iroh-tunnel
```

This puts `delayed` (`delayed.exe` on Windows) on your PATH. No Rust on the
other machine? Copy the binary from `iroh-tunnel/target/release/` built on the
same OS and CPU.

**2. On the host**, set up OpenCode once (`opencode`, then `/connect` and
`/models`), then start everything from a folder of your choice. To use this
machine's Claude Code login instead of an API key, run `claude auth login`
first and connect **Claude Agent** (see [Claude Agent](#claude-agent)):

```sh
delayed host
```

It starts OpenCode on `127.0.0.1:4096`, opens the tunnel, writes
`iroh-ticket.json` and prints a password.

**3. On the other machine**, copy `iroh-ticket.json` into a folder, then from
that folder:

```sh
delayed connect --secret <password>     # leave running
opencode --server http://127.0.0.1:4096  # in a second terminal
```

That's it. Ctrl-C on the host stops OpenCode and the tunnel together.

### Claude Agent

OpenCode's **Claude Agent** provider runs Claude Code *on the host* and uses
that machine's login, so the other machine needs no Claude account of its own.

```sh
claude auth login                    # on the host, once
opencode auth login claude-agent     # or /connect, then Claude Agent
claude --version                     # must be 2.1.248 or newer
```

Model references come from Claude Code, such as `claude-agent/opus`. Effort
levels are variants, so allow them with `variants = ["low", "medium", "high"]`.
A subscription reports no per-request cost, so `daily_usd` never trips; cap
these sessions with `daily_tokens` and `prompts_per_minute` instead.
`delayed host` warns if `claude` is missing or too old, or if someone has a
`daily_usd` limit that cannot work.

> A subscription is still one person's account. This is the convenient path
> for your own devices; see [Multiple people](#multiple-people) before
> sharing it with anyone else.

## Architecture

```mermaid
flowchart LR
  subgraph client["Other machine"]
    oc["opencode (TUI)"] -->|"HTTP<br>127.0.0.1:4096"| con["delayed connect"]
  end

  subgraph host["Host machine"]
    subgraph d["delayed host"]
      gw["Gateway<br>auth · rules · filtering"]
      gate[("Gate<br>usage · sessions · log")]
      dash["Dashboard<br>127.0.0.1:4100"]
      gw <--> gate
      dash <--> gate
    end
    srv["opencode serve<br>127.0.0.1:4096"]
    gw -->|"HTTP + host password"| srv
    srv -. "event stream" .-> gate
  end

  con ==>|"iroh QUIC stream<br>(encrypted, peer-to-peer)"| gw
  relay(["iroh relay<br>(only if no direct path)"]) -.- con
  relay -.- gw
```

**What happens to one request:**

```mermaid
sequenceDiagram
  participant T as opencode (TUI)
  participant C as delayed connect
  participant G as delayed host (gateway)
  participant O as opencode serve

  T->>C: HTTP request (local TCP)
  C->>G: new QUIC stream, first 32 bytes = sha256(token)
  G->>G: who is this? blocked?
  G->>G: route allowed? their session? model allowed? under limits?
  alt refused
    G-->>T: 403 / 429 with the reason (logged)
  else allowed
    G->>O: request + host's password (location/model/permissions rewritten if needed)
    O-->>G: response
    G-->>T: response (session lists and events filtered to theirs)
  end
  O--)G: event stream: token usage per session, charged to its owner
```

**The pieces** (`iroh-tunnel/src/`):

| File | Role |
| --- | --- |
| `main.rs` | Command-line interface (clap) |
| `host.rs` | `delayed host`: password, starting and stopping OpenCode, wiring it all up |
| `proxy.rs` | The gateway: one HTTP server per iroh stream. Checks rules, rewrites requests, filters lists and events, watches usage |
| `gate.rs` | Shared state: who owns which session, usage today, rate limits, live connections, the request log. Saved to `delayed-state.json` |
| `config.rs` | `delayed.toml` (people and their limits), reloaded on change; `add-user` |
| `dashboard.rs`, `dashboard.html` | The host's web dashboard |
| `connect.rs` | `delayed connect`: local TCP port → iroh |
| `serve.rs` | `delayed serve`: plain tunnel to any local port, no rules |
| `relay.rs` | `delayed relay`: Anthropic-compatible `/v1/messages` over iroh, with the same people, model rules and limits |
| `identity.rs` | Key files, tickets, tokens, iroh endpoint setup |

**Design notes**

- **Identity:** each side has a key file (`.iroh-secret`, `.iroh-secret-client`),
  so its endpoint ID survives restarts. The ticket is that ID plus the relay
  and current addresses; the bare ID alone is also enough, since iroh looks
  the rest up.
- **Auth:** every stream opens with `sha256(token)`. The host looks the hash up.
  An unknown or blocked token is dropped before any HTTP is read. OpenCode's own
  password never leaves the host: the gateway adds it to each request.
- **Ownership:** a session belongs to whoever created it. Sessions OpenCode
  starts by itself (sub-agents) inherit their parent's owner. The gateway learns
  about them from OpenCode's event stream.
- **Usage:** OpenCode reports running token and cost totals per session. The
  gateway charges the growth since its last check to the session's owner.
  Totals reset at 00:00 UTC. Subscription-backed `claude-agent` sessions report
  no cost, so `daily_usd` cannot cap them; use `daily_tokens`.

## Multiple people

> [!IMPORTANT]
> **Use an API key for this.** A Claude subscription (Pro, Max or a Team seat)
> is for one person, and letting others use it breaks Anthropic's terms,
> whatever sits in front of it. Run the host's OpenCode on an API key (or
> another provider billed per use) that you're allowed to share.
>
> `claude-agent/*` changes only the mechanism, not the rule: it is fine for
> your own devices, but it is still one person's login.

**Add a person.** This creates or extends `delayed.toml` and prints their
token:

```sh
delayed add-user alice
```

Send them `iroh-ticket.json` and their token privately. They run the same two
commands as in the quick start, with their token as `--secret`:

```sh
# on their machine
delayed connect --secret <their token>          # leave running
opencode --server http://127.0.0.1:4096         # second terminal
```

They don't need Claude, an API key, or any `opencode auth login`; the model and
account stay on the host. Once `delayed.toml` exists, only the people listed in
it can get in. Use `admin = true` for your own devices.

**Set their limits** in `delayed.toml`. A running host applies changes within a
few seconds:

```toml
[[user]]
name = "alice"
token = "…"
models = ["anthropic/claude-sonnet-*"]          # provider/model, * matches anything
default_model = "anthropic/claude-sonnet-5-5"   # used when they don't pick one
# This machine's Claude Code login instead:
# models = ["claude-agent/*"]
# default_model = "claude-agent/opus"
variants = ["low", "medium"]                    # effort levels allowed
daily_tokens = 1_000_000                        # resets 00:00 UTC
daily_usd = 5.0                                 # only providers that report cost
prompts_per_minute = 6
workdir = "/home/me/shared/alice"               # every request runs here
shell = false                                   # terminal and shell routes
files = false                                   # file browser routes
permissions = [{ action = "bash", resource = "*", effect = "ask" }]
blocked = false
# admin = true                                  # no limits at all
```

With `claude-agent/*` there is no reported cost, so `daily_usd` cannot cap
those sessions; use `daily_tokens`.

**What each person gets:**

| | |
| --- | --- |
| ✅ Their own sessions | Lists and the live event stream show only theirs |
| ✅ Models and effort you allow | Checked when they create a session or switch model |
| ✅ Up to their limits | Checked before every prompt |
| 🚫 Other people's sessions | "not your session" |
| 🚫 Host settings | Credentials, integrations, config, plugins, MCP servers, imports |
| 🚫 Shell and files | Unless you set `shell = true` / `files = true` |

## Model relay

`delayed relay` shares the model and nothing else. The host forwards
Anthropic API requests upstream; the other machine keeps its own OpenCode,
working folder, shell and tools. Nothing from the other machine is executed on
the host.

```mermaid
flowchart LR
  subgraph client["Other machine"]
    oc["opencode<br>(own files, tools)"] -->|"Anthropic API<br>127.0.0.1:4097"| con["delayed connect"]
  end
  subgraph host["Host machine"]
    rel["delayed relay<br>auth · model rules · limits"]
  end
  con ==>|"iroh QUIC"| rel
  rel -->|"HTTPS"| api["api.anthropic.com"]
```

Setup takes three steps.

**1. On the host**, with an API key you are allowed to share:

```sh
export ANTHROPIC_API_KEY=sk-ant-...
delayed add-user alice          # prints alice's token
delayed relay                   # leave running
```

`delayed relay` prints the host id and a ready-made command. The id stays the
same across restarts, so send it once.

**2. Send the other person** the host id and their token, privately. Nothing
else: no ticket file.

**3. On the other machine**, connect and leave it running:

```sh
delayed connect --listen 127.0.0.1:4097 --ticket <host id> --secret <token>
```

iroh finds the host from its id, through NATs and firewalls, with no port
forwarding. (`--ticket` also still takes the JSON from `iroh-ticket.json`.)

Then add a provider to that machine's `opencode.json` and pick its models with
`/models`:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "provider": {
    "delayed": {
      "npm": "@ai-sdk/anthropic",
      "name": "delayed relay",
      "options": {
        "baseURL": "http://127.0.0.1:4097/v1",
        "apiKey": "{env:DELAYED_TOKEN}"
      },
      "models": {
        "claude-sonnet-5-5": {},
        "claude-opus-5-5": {}
      }
    }
  }
}
```

`apiKey` is the same token given to `--secret` (here read from
`DELAYED_TOKEN`). The relay serves `POST /v1/messages`,
`POST /v1/messages/count_tokens` and `GET /v1/models`, with or without the
`/v1` prefix.

**People and limits** come from the same `delayed.toml` as `delayed host`.
Without it the relay runs in single-user mode with the host secret
(`.server-password`, `DELAYED_SECRET` or `OPENCODE_PASSWORD`). In the relay:

- `models` match bare Anthropic IDs (`claude-sonnet-*`); a provider prefix
  such as `delayed/claude-sonnet-*` is also accepted. `GET /v1/models` lists
  only the ones each person may use.
- `daily_tokens`, `prompts_per_minute` and `blocked` apply. Tokens are counted
  from each response's `usage`, streamed or not.
- `daily_usd`, `variants`, `workdir`, `shell`, `files` and `permissions` do
  nothing: there is no cost reported and no session or tools on the host.

**Credentials**, first match wins: `ANTHROPIC_API_KEY`, then
`CLAUDE_CODE_OAUTH_TOKEN`, then the Claude Code login in
`~/.claude/.credentials.json` (`--credentials` to point elsewhere), refreshed
as it expires.

> [!WARNING]
> Without `ANTHROPIC_API_KEY` the relay presents this machine's Claude Code
> subscription login as Claude Code. Every request spends that one person's
> plan, and letting anyone else use it breaks Anthropic's terms (see
> [Terms of use](#terms-of-use)); it can get the account restricted. Use an API
> key whenever someone other than you connects.

**Dashboard and testing:** `--dashboard-port 4100` turns on the same
dashboard as `delayed host` (off by default). `--listen 127.0.0.1:4098` also
serves plain HTTP without iroh, authenticated by `x-api-key` or
`Authorization: Bearer`, which is handy for `curl`.

## Dashboard

While the host runs, open **http://127.0.0.1:4100** on the host.

- **People:** online or offline, tokens and spend today against their limits,
  prompt count, sessions and settings
- **Activity:** a live feed of prompts (full text), model changes and every
  refusal with its reason. Filter it by person or to just prompts or refusals.
- **Block:** refuse a person and close their connections. This survives restarts.
- **Disconnect:** close their connections now. They can reconnect.

Everything shown there is also in `delayed-log.jsonl` (one JSON object per
line) for your own tools.

## Reference

| Command | Runs on | Does |
| --- | --- | --- |
| `delayed host` | host | Start OpenCode, the gateway and the dashboard |
| `delayed add-user NAME` | host | Add a person to `delayed.toml`, print their token |
| `delayed connect --secret S` | other machine | Local port → host over iroh |
| `delayed serve --secret S` | host | Plain tunnel to a server you started yourself (`--target`) |
| `delayed relay` | host | Share only the model as an Anthropic-compatible API ([Model relay](#model-relay)) |

`delayed <command> --help` lists every flag and its default. The common ones:

| Flag | Default | |
| --- | --- | --- |
| `host --port` | `4096` | OpenCode's port on the host |
| `host --users` | `delayed.toml` | People file; without it, single-user mode |
| `host --dashboard-port` | `4100` | `0` turns the dashboard off |
| `host --opencode` | from PATH | Path to `opencode` |
| `connect --ticket` | `@iroh-ticket.json` | Host id, JSON, `@file` or a path |
| `connect --listen` | `127.0.0.1:4096` | Local address for `opencode --server` (use `127.0.0.1:4097` for the relay) |
| `relay --users` | `delayed.toml` | People file; without it, single-user mode |
| `relay --dashboard-port` | `0` (off) | Dashboard port on 127.0.0.1 |
| `relay --listen` | none | Extra plain-HTTP address for testing |
| `relay --upstream` | `https://api.anthropic.com` | Anthropic API base URL |
| `relay --credentials` | `~/.claude/.credentials.json` | Claude Code login, when no API key is set |

**Files** (in the folder you run from; all are git-ignored):

| File | Side | Contains | Share it? |
| --- | --- | --- | --- |
| `iroh-ticket.json` | host → client | How to reach the host | Only with people you let in |
| `.iroh-secret` / `.iroh-secret-client` | each | That machine's private key | Never |
| `.server-password` | host | OpenCode's password (single-user secret) | Never; it's your token in single-user mode |
| `delayed.toml` | host | People, tokens, limits | Never |
| `delayed-state.json` | host | Usage, session owners, blocks | No |
| `delayed-log.jsonl` | host | Request log, including prompts | No |
| `delayed-relay-state.json` | host | Relay usage and blocks | No |
| `delayed-relay-log.jsonl` | host | Relay request log (model, tokens; no prompt text) | No |

The password can also come from `DELAYED_SECRET` or `OPENCODE_PASSWORD`, and
`--secret` from `DELAYED_SECRET`.

## Security

- **Traffic** is end-to-end encrypted by QUIC. iroh relays only help peers find
  each other or relay encrypted bytes. They see endpoint IDs and timing, not
  content.
- **Nothing listens publicly.** OpenCode and the dashboard bind to `127.0.0.1`.
  The tunnel only accepts peers with a valid token.
- **The dashboard** rejects requests addressed to other host names (DNS
  rebinding) and only accepts button presses from its own page.
- **Private files** (keys, password, people file, state, log) are written
  readable only by you.
- **The agent runs on the host.** Whoever you let in can have OpenCode edit
  files and run commands on your machine, within its tools. Use `workdir` and
  `permissions`, and only add people you trust.
- **The relay runs nothing.** It forwards model requests only; tool calls
  execute on the other machine.
- **Limits are checked before each prompt.** Usage is counted from what OpenCode
  reports, so the prompt that crosses a limit still finishes.

## Terms of use

- ✅ Your own machines with your own account: this is just remote access to your
  own OpenCode.
- ✅ Several people on an API key you're allowed to share, with limits.
- ❌ Sharing a personal or team-seat subscription login with other people,
  reselling access, or exposing it publicly. If your login comes from work,
  check your organization's policy first.

## License

MIT. See [LICENSE](LICENSE).
