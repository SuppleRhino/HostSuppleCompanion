# Host history + OpenTelemetry plan

Draft, 29 Dec 2026. Target release: Host v0.3.0 (current is v0.2.3).

## Decisions

- **Grafana target:** Grafana Cloud (OTLP gateway).
- **Capture cadence:** hourly on change (at most one snapshot per hour), plus a guaranteed 12-hour heartbeat even when nothing changed.
- **Snapshot content:** compact per-character summary and roster totals (no notes, checklist text or talent plans).
- **OTLP:** the host pushes OTLP directly with the OpenTelemetry Rust SDK. No Alloy service.
- **Infinity role:** secondary reader for the raw monthly history files (Grafana on the LAN, or Grafana Cloud via a PDC agent), not the charting engine.
- **MCP:** yes, as the build/deploy/verify tool. The Grafana Cloud MCP server (hosted, OAuth) is connected to OpenCode so the agent can create the folder, push dashboards, verify real metric/log names, run panel queries and create the alert rule against the live stack. Repo JSON stays the source of truth; MCP never handles host/Cloud tokens.
- **Setup guide:** the detailed click-by-click Grafana Cloud instructions live in `docs/grafana-cloud-setup.md` and ship as `observability/README.md`.

Why no Alloy: Grafana Cloud calls direct SDK export the quickstart architecture and Alloy the production one. For one home host this is fine. Direct OTLP has no disk-buffered retry, so a failed export loses that delivery. Mitigations: the local history file is the source of truth, metric gauges re-send current state every export, and a `backfill-otlp` command can replay stored snapshots as log records. Because the host speaks standard OTLP, pointing `endpoint` at a local Alloy later is a config change, not a code change.

### MCP in one paragraph

MCP is not part of the runtime data path (that stays host -> OTLP -> Mimir/Loki). It removes the manual Grafana clicking during build and after each host release. What changes in the plan: dashboards are applied and verified through MCP instead of hand-imported, the alert rule is created through MCP, and real Prometheus/Loki names are confirmed with discovery tools before the dashboards are finalized. Full instructions are in `docs/grafana-cloud-setup.md` Part D.

### Why OTLP over an Infinity-only or custom-plugin approach

| Approach | Long time charts | Effort / risk |
| --- | --- | --- |
| OTLP to Grafana Cloud (chosen) | Data stored in Mimir/Loki; fast PromQL/LogQL, Explore, alerting, retention per plan; host can be offline and history stays | SDK dependencies and token config, covered by tests and `otlp-test` |
| Infinity reading host JSON only | No time-series storage: every panel fetches and parses JSON at query time; nested per-character arrays need JQ/UQL per panel; alerting only with backend parser; no history when files are pruned | Small host work, most dashboard effort; Grafana Cloud needs a PDC agent to reach the LAN |
| Custom Grafana datasource plugin | Full control of frames and queries | Plugin build, signing and release cycle; Grafana Cloud only runs signed plugins; high maintenance for two dashboards |

So the host keeps both outputs: OTLP for storage and charts, and the JSON history files + HTTP routes as the portable source that Infinity (or anything else) can read when useful.

## Architecture

```text
Remote apps --PUT/import--> Supple Companion Host (Rust service) --> companion-data.json
                                  |
                                  +-- capture worker (60s tick)
                                  |     +-- history\months\YYYY-MM.json   (Infinity-ready array)
                                  |     +-- history\latest.json, index.json
                                  |     +-- OTel log record  event=snapshot
                                  |
                                  +-- GET /api/v1/history/...  (bearer token)
                                  |
                                  +-- OTLP/HTTPS --> Grafana Cloud OTLP gateway
                                                        +-- metrics -> Prometheus/Mimir -> charts
                                                        +-- logs    -> Loki -> snapshot history + host events
```

## 1. Snapshot record (`schema: 1`)

```json
{
  "schema": 1,
  "capturedAt": "2026-12-29T12:00:00Z",
  "reason": "change",
  "changed": true,
  "revision": 42,
  "roster": {
    "characters": 14,
    "created": 9,
    "planned": 5,
    "byFaction": { "alliance": 6, "horde": 7, "skyborne": 1, "unknown": 0 },
    "byClass": { "warrior": 3, "mage": 2 },
    "maxLevel": 60,
    "totalLevels": 310
  },
  "characters": [
    {
      "id": "chr_...",
      "name": "Supple Rhino",
      "realm": "Normal",
      "faction": "alliance",
      "race": "human",
      "class": "warrior",
      "role": "tank",
      "status": "created",
      "level": 60,
      "professions": ["mining", "blacksmithing"],
      "professionSkill": { "mining": 300, "blacksmithing": 285 },
      "talentPoints": { "available": 51, "spent": 48, "planned": 51 },
      "checklist": { "done": 4, "total": 10 },
      "crafting": { "done": 2, "total": 6 },
      "currency": { "gold": 123, "silver": 45, "copper": 67 },
      "lastUpdatedAt": "2026-12-28T21:14:00.000Z"
    }
  ]
}
```

All fields except `schema`, `capturedAt`, `reason`, `changed`, `revision`, `roster` and the character identity fields are optional in output. The extractor tolerates missing or legacy-shaped fields the same way `web/character.html` does.

Derivation rules:

- `status`: `"created"` only when the document says `"created"`, otherwise `"planned"` (same as `statusOf` in the client).
- `level`: clamped 1-60 for created characters, `null` for planned.
- `professions`: ids from `professions[]`. `professionSkill`: numeric entries from `profSkill{}` clamped 0-300.
- `talentPoints.available`: `0` for planned, otherwise `max(0, min(60, level) - 9)` (51 at level 60).
- `talentPoints.spent`: sum of positive ranks in `talentNodes[]`, falling back to the legacy nested `talents{}` object. `planned`: `talentPlan.length`.
- `checklist`: array length and count of `done === true`. `crafting`: same over `crafting.items[]`; `null` when absent.
- `currency`: integers when present, otherwise `null`.
- `realm`: `armory.realm` when present. `lastUpdatedAt`: `updatedAt` or `savedAt`.
- `reason`: `startup | change | heartbeat | manual`.
- `changed`: current store revision differs from the previous snapshot's revision.

No free text (notes, checklist text, talent names, character plans) leaves the host.

## 2. Capture rules

- Worker ticks every 60 seconds and runs once at startup. A single capture happens under `store_lock` so the revision and the snapshot match.
- Capture when **changed and at least 60 minutes since the last snapshot** (`change`, configurable `changeIntervalMinutes`), or when **at least 12 hours since the last snapshot** regardless of change (`heartbeat`, configurable `heartbeatHours`). Exception: the first real save after an empty startup snapshot (previous revision `0`) is captured immediately so first-run data does not wait an hour.
- On startup: capture immediately if there is no snapshot yet, if the stored revision differs from the latest snapshot's revision (changes made while the service was down), or if the heartbeat is overdue (`startup`).
- `snapshot` CLI command forces a capture (`manual`).
- Idle: 2 records/day. Active: up to 1/hour plus heartbeats.
- Snapshot failure is logged to `host.log` and never fails a `PUT` or import. Writes are atomic (temp file + rename). Timestamps are UTC RFC 3339 seconds.

## 3. Local history files (Infinity-ready)

```text
C:\ProgramData\SuppleCompanionHost\history\
  index.json               { schema, firstCapturedAt, lastCapturedAt, snapshotCount, months: [{ month, count, file, firstCapturedAt, lastCapturedAt }] }
  latest.json              last snapshot object
  months\2026-12.json      JSON array of snapshots for that UTC month
```

- Monthly JSON arrays are chosen over JSONL because the Infinity JSON parser reads arrays directly.
- Rewrite of the current month is atomic. Size is roughly 1-8 KB per snapshot with 10-30 characters, so about 5-60 MB per year depending on activity. No pruning by default; add `keepMonths` later if needed.
- History directory lives under the host dir so `SUPPLE_HOST_DIR` moves it too; override with `history.dir`.

Host routes (all need `Authorization: Bearer <token>`; a read-only `historyToken`, generated by `init`, is accepted as well):

| Route | Returns |
| --- | --- |
| `GET /api/v1/history/index` | `index.json` |
| `GET /api/v1/history/latest` | `latest.json` |
| `GET /api/v1/history/months/{YYYY-MM}` | the month's JSON array, 404 if absent |

The read-only token is rejected on store/import routes. `show` prints the history path, history URL and read-only token (not the OTLP token).

Infinity recipe (works when Grafana can reach the host, e.g. a LAN Grafana or a later tunnel): type Infinity, URL `http://<host>:47832/api/v1/history/months/2026-12`, header `Authorization: Bearer <historyToken>`, parser JSON, root `$`, columns auto.

Grafana Cloud cannot reach a LAN host directly. Two supported ways to make Infinity work from the cloud:

- **Private data source connect (PDC):** run Grafana's PDC agent on the LAN (outbound SSH tunnel to Grafana Cloud), select it in the Infinity data source's Private data source connection setting, and query the host URL as usual. No inbound ports. Detailed steps, including the `PermitRemoteOpen` restriction to the host port, are in `docs/grafana-cloud-setup.md`.
- **Tunnel / reverse proxy or syncing month files** to a reachable URL or object store.

Infinity is for tables and ad-hoc checks over the raw JSON; long-term charts stay on the OTLP metrics because those are stored in Grafana Cloud. PDC + Infinity dashboard panels are phase 3.

## 4. OpenTelemetry (direct OTLP)

### Config

`config.json` keeps existing keys and adds optional sections. Old config files load unchanged (`serde` defaults: history enabled, OTLP disabled).

```json
{
  "bind": "0.0.0.0",
  "port": 47832,
  "dataFile": "C:\\ProgramData\\SuppleCompanionHost\\companion-data.json",
  "token": "generated-token",
  "history": {
    "enabled": true,
    "dir": "C:\\ProgramData\\SuppleCompanionHost\\history",
    "changeIntervalMinutes": 60,
    "heartbeatHours": 12,
    "historyToken": "generated-read-token"
  },
  "otlp": {
    "enabled": false,
    "endpoint": "https://otlp-gateway-prod-REGION.grafana.net/otlp",
    "instanceId": "123456",
    "token": "glc_...",
    "metricsEnabled": true,
    "logsEnabled": true,
    "metricsIntervalSeconds": 60
  }
}
```

- Endpoint, instance ID and token come from the Grafana Cloud stack's **OpenTelemetry** tile. The SDK appends `/v1/metrics` and `/v1/logs` to the base endpoint.
- Auth header is `Authorization: Basic base64(instanceId:token)`. The Cloud access policy token needs `metrics:write` and `logs:write`.
- `OTEL_EXPORTER_OTLP_ENDPOINT` / `OTEL_EXPORTER_OTLP_HEADERS` env vars override the config for testing.
- HTTPS only (rustls); the token is never logged.

### Crates and code

- `opentelemetry = "0.33.1"`, `opentelemetry_sdk = "0.33.1"` (`rt-tokio`, metrics, logs), `opentelemetry-otlp = "0.33.1"` (OTLP/HTTP protobuf, reqwest client + rustls, metrics, logs). Exact feature names to be confirmed against 0.33 at implementation; exporter pulls `reqwest 0.13` with rustls.
- New modules: `src/history.rs` (snapshot model, derivation, capture worker, file store) and `src/telemetry.rs` (OTLP setup, observable gauges, log emit, `otlp-test`). `main.rs` keeps service/routes/config and dispatches CLI commands.
- No tracing layer: the existing `log()` function stays the local logger, and call sites also emit structured OTel log records.
- Release profile (LTO, size, strip) stays. Expect the exe to grow a few MB; no new services, ports or installer dependencies.

Resource attributes: `service.name=supple-companion-host`, `service.namespace=supple`, `service.version=<crate version>`, `service.instance.id=<hostname>`, `host.name=<hostname>`, `deployment.environment=home` (configurable).

### Signals sent to Grafana Cloud

| Signal | Default | Switch | What it carries |
| --- | --- | --- | --- |
| Metrics | On | `otlp.metricsEnabled` | Every number the dashboards and alerts use: level, profession skill, talent points, checklist/crafting counts, currency, roster counts, snapshot freshness, store revision |
| Logs | On | `otlp.logsEnabled` | One structured record per snapshot (full compact JSON) + host events (start, stop, saves, imports, errors) |
| Traces | Never | - | Not instrumented |
| Profiles | Never | - | Not instrumented |
| Local history files | Always (history enabled) | `history.enabled` | `history\months\*.json` for Infinity / permanent archive; never ingested into Grafana Cloud |

So the options are: **metrics + logs** (default), **metrics only** (`logsEnabled: false`), or logs only (`metricsEnabled: false`, not useful on its own). Metrics only still gives every chart and the staleness alert; it drops the Loki panels on the Host & history dashboard (snapshot history table, host events, snapshots-per-day) and removes the tiny log ingest (~10 MB/month). Recommendation: keep both on - the log volume is negligible and the snapshot records are what let you inspect exactly what a past snapshot contained.

### Metrics

Observable gauges backed by the latest snapshot (or current store state), collected by a periodic reader every `metricsIntervalSeconds`. OTel names below; Grafana Cloud maps them to Prometheus names such as `supple_character_level` (verify in Explore).

| OTel metric | Attributes | Meaning |
| --- | --- | --- |
| `supple.character.level` | character_id, character, class, faction, race | level of each created character |
| `supple.character.profession.skill` | above + profession | skill rank 0-300 per known profession |
| `supple.character.talent_points_available` | character attrs | max points for the level |
| `supple.character.talent_points_spent` | character attrs | points actually spent |
| `supple.character.talent_points_planned` | character attrs | `talentPlan` entries |
| `supple.character.checklist.done` / `.total` | character attrs | checklist progress (created characters) |
| `supple.character.crafting.done` / `.total` | character attrs | crafting progress when present |
| `supple.character.currency_copper` | character attrs | total copper when currency present |
| `supple.roster.characters` | status | roster count by status |
| `supple.roster.characters_by_faction` | faction | roster count by faction |
| `supple.roster.max_level` | - | highest created level |
| `supple.history.snapshots_total` | - | stored snapshot count |
| `supple.history.last_snapshot_timestamp` | - | unix seconds of latest snapshot |
| `supple.store.revision` | - | current store revision |

Staleness is computed in PromQL: `time() - supple_history_last_snapshot_timestamp_seconds`.

### Logs

- One log record per snapshot (`INFO`), timestamp `capturedAt`, body = compact JSON of the snapshot, attributes `event=snapshot`, `reason`, `changed`, `revision`, `characters`, `schema=1`.
- Host events already written to `host.log` are mirrored: start, listening, stop, saved revision, imported revision, rejected write/import, snapshot errors. Severity maps to INFO/WARN/ERROR.
- OTLP export failures are written to `host.log` only (rate-limited), never emitted through OTLP, so a failing exporter cannot feed itself.
- Export uses a batch log processor; host requests never wait on Grafana Cloud.

### CLI additions

- `snapshot` - capture now (manual) and print the written file path.
- `otlp-check --endpoint URL --instance-id ID` with the token read from stdin (or `SUPPLE_OTLP_TOKEN`), no config needed - sends one probe log record and one probe metric datapoint through the same exporter stack as runtime, waits up to 10 s, classifies failures (DNS/TLS/timeout, 401, 403, 404, 5xx) and exits 0/1. Used by the installer before anything is written to disk.
- `otlp-test` - same probe using the saved `config.json` (no arguments). Used after install, by `Host_Checker -TestOtlp` and during troubleshooting.
- Probe payload carries `supple.companion.otlp_test` (gauge, attribute `source=cli`) and a log record with `event=otlp_test`, so it never mixes with real dashboard queries.
- `init` accepts `--otlp-endpoint` and `--otlp-instance-id`; the token comes from stdin or `SUPPLE_OTLP_TOKEN` (never argv). With no OTLP flags, `init` keeps any existing `history`/`otlp` sections intact so upgrades and re-installs do not wipe the configuration.
- `backfill-otlp [--from YYYY-MM] [--to YYYY-MM]` (phase 3) - replay stored snapshots as log records to fill gaps from downtime or before OTLP was enabled.
- `show` - also prints history path/URL/read token and whether OTLP is enabled (never the OTLP token).

### Installer-time Grafana connection check (`installer.nsi`)

Yes, the installer is the right place to prove the connection - it runs as admin on the host machine, with the user's Grafana portal still open and the token on the clipboard. Design:

- New optional NSIS page after **Directory**: **Grafana Cloud (optional)**.
  - Checkbox "Send metrics and logs to Grafana Cloud (OTLP)" - off by default on a fresh install (nothing leaves the LAN unless ticked).
  - When ticked: **OTLP endpoint**, **Instance ID**, **Access policy token** (masked field). A short hint lists the required scopes (`metrics:write`, `logs:write`) and points to `observability/README.md`. A **Test connection** button runs the check immediately; Next runs it if not tested yet.
- The check calls `supple-companion-host.exe otlp-check` from `$INSTDIR` (the just-copied binary), so it uses the exact same TLS, proxy and protobuf code as the running service. The token is passed through a temporary file in `$PLUGINSDIR` (removed right after) or an environment variable, never on the command line.
- Result handling:
  - **OK**: `init` is run with the OTLP values (token via stdin/file), config is written with `otlp.enabled = true`, install continues and the service starts.
  - **Failure**: dialog shows the classified error and what to check (401 -> instance ID/token; 403 -> missing scope; 404 -> endpoint URL; timeout/TLS -> egress 443/proxy) with **Retry**, **Continue anyway** and **Skip Grafana**. Installation is never aborted because of Grafana - OTLP is optional and local history works offline. "Continue anyway" saves the settings so exports begin once connectivity is fixed; "Skip Grafana" installs with OTLP off.
- Upgrades/re-installs: if `config.json` already has OTLP settings, the page starts on "Keep existing Grafana Cloud settings" and `init` preserves the existing `history`/`otlp` sections. A "Change" tick reveals the fields. The token is never prefilled or printed.
- Finish page: add a status line, e.g. `Grafana Cloud: connected (metrics + logs accepted)` or `Grafana Cloud: not configured`, next to the existing connection details link.
- Security: the token is never echoed in the install log; installer applies `icacls` to `config.json` and `connection.txt` so only Administrators and SYSTEM can read them (they now hold the Grafana token as well as the LAN token).
- Scope limits: the installer check proves DNS, TLS, outbound 443, auth and scopes at install time. It does not prove the dashboard/alerts exist (MCP or manual import), and it cannot prevent later network failures - that is what `Host_Checker -TestOtlp`, `host.log` and the staleness alert cover.

## 5. Grafana Cloud deliverables

- `observability/README.md` (from `docs/grafana-cloud-setup.md`): detailed Grafana Cloud setup - find the OTLP endpoint and instance ID, create the access policy token with `metrics:write` + `logs:write`, edit `config.json`, restart, run `otlp-test`, Explore verification queries for every metric and log stream, dashboard import steps, optional staleness alert rule, optional PDC + Infinity datasource configuration for raw history, troubleshooting table, secrets summary.
- `observability/dashboards/supple-companion-roster.json` (UID `supple-companion-roster`): home / navigational springboard - roster stats, growth, level bars, character table with drill-down links, recent snapshots.
- `observability/dashboards/supple-companion-character.json` (UID `supple-companion-character`): character journey - character picker, hero stats, level / profession / talent / goal / economy trends.
- `observability/dashboards/supple-companion-host.json` (UID `supple-companion-host`): host and history - snapshot freshness hero, age and revision trends, snapshot cadence, snapshot records and host events (Loki panels hidden or absent when logs are disabled).
- Design details are in section 5c. Dashboards use datasource template variables so they import against any stack's Prometheus and Loki data sources; the same files are pushed through MCP with placeholders resolved.
- `observability/alerting/staleness-rule.json` (reference of the rule created via MCP, not applied by a script).

## 5a. MCP-assisted provisioning (build and verify)

Server: **Grafana Cloud MCP server** at `https://mcp.grafana.com/mcp/<stack>.grafana.net` (Streamable HTTP, OAuth 2.1). Local OSS `mcp-grafana` with a service account token is the fallback if Assistant is unavailable on the stack or tool areas are not offered.

OpenCode setup (once the stack URL is known): `opencode mcp add grafana --global --url https://mcp.grafana.com/mcp/<stack>.grafana.net`, then `/mcps` -> sign in -> consent with Read + Write access and areas Dashboards, Observability, Alerting & incident response (Administration only if installing Infinity).

| Task | Via MCP | Notes |
| --- | --- | --- |
| Find Prometheus/Loki data sources | Yes | `list_datasources` returns the auto-provisioned `grafanacloud-*-prom` / `-logs` UIDs |
| Create folder `Supple Companion` | Yes | `create_folder`, stable UID `supple-companion` |
| Push all three dashboards | Yes | `update_dashboard` with full JSON or patch; repo JSON is templated with `DS_PROMETHEUS` / `DS_LOKI` placeholders that the agent resolves to real datasource objects |
| Confirm real metric names/labels | Yes | `list_prometheus_metric_names`, `query_prometheus`; fixes repo JSON if OTel suffixing differs |
| Confirm logs/snapshot records | Yes | `query_loki_logs` with `{service_name="supple-companion-host"}` and `| event="snapshot"` |
| Validate every panel | Yes | `run_panel_query` over a real time range and `get_panel_image` for visual review |
| Create staleness alert rule | Yes | `alerting_manage_routing` (read existing contact points) then `alerting_rules_write`; no-data state = Alerting; do not create contact points or edit policies without asking |
| Install Infinity plugin / non-secret datasource settings | Partly | `install_plugin`, `create_datasource`; bearer token and PDC selection still manual |
| Cloud access policy token + OTLP endpoint/instance ID | No | Cloud Portal / grafana.com; MCP is stack-scoped |
| Host `config.json`, service restart, `otlp-test` | No | Local machine and secrets |
| PDC agent install + token | No | Local install (see setup guide) |

Guardrails:

- Repo dashboard JSON is the single source of truth. Change the repo first, then push through MCP with a save message containing the commit SHA. Never edit dashboards outside the `Supple Companion` folder.
- Stable dashboard UIDs (`supple-companion-roster`, `supple-companion-character`, `supple-companion-host`) make re-pushes idempotent updates. Import variables are kept in the repo copy so manual import still works.
- No secrets in prompts or dashboard JSON. The MCP connection only needs datasource names/UIDs and the resources it creates.
- Hosted MCP tool areas are in public preview; if the consent page does not show areas, a Write connection includes Raw API & CLI. In that case prefer the local OSS server with a dedicated service account and a narrow role.

## 5b. Cost and free-tier headroom

Grafana Cloud Free (as of Dec 2026) includes 10,000 active metric series, 50 GB each for logs/traces/profiles, 3 active users and **14-day retention**. A rough worst-case estimate for this project, with 30 characters and 5 professions each:

| Signal | Estimate | Free allowance | Share |
| --- | --- | --- | --- |
| Active metric series | ~400-450 (level 30, profession skill 150, talent 90, checklist 60, crafting 60, currency 30, roster/host ~10) | 10,000 | ~4% |
| Metric samples at 60 s | ~19M/month (not the billing unit; series count is) | 10,000 series | - |
| Logs from snapshots (hourly max) | ~10-15 KB/snapshot, <=24/day -> ~10 MB/month | 50 GB/month | <0.03% |
| Logs from host events | tens of KB/month | 50 GB/month | negligible |
| Traces/profiles | none | 50 GB each | 0 |

Even 100 characters with all professions is ~1,500 series (~15% of the free allowance). The plan deliberately avoids per-talent or per-checklist-item series, which is what would drive cardinality. No traces are sent.

The real limitation is **retention, not volume**: Free keeps 14 days of metrics and logs, which is not "long time charting". Pro keeps 13 months of metrics and 30 days of logs; multi-year charts need the local `history\` archive (served to Infinity via LAN or PDC) or longer retention. The hosted Grafana MCP connection also counts as one Grafana Assistant active user, not as telemetry volume.

If the stack is Pro, the volumes above cost effectively nothing. If it must stay Free, the setup works for day-to-day charts within 14 days, but the archive/long-term requirement makes Pro (or Infinity over local files) necessary.

## 5c. Dashboard design (Golden Grot-informed)

Looked at recent Golden Grot winners before designing:

- **Grant Chase (2025 professional, Morro Bay wastewater):** the homepage is a "navigational springboard" - a left-to-right journey with columns as process areas and buttons that drill deeper; lab data and camera feeds sit beside live values so the picture is complete.
- **Ruben Fernandez (2024 commute, 2025 ISS):** one focused question per dashboard; live values paired with surrounding context (where it is, what is passing, day or night); a location input personalises it and human context keeps people watching.
- **Mohamed Adem (2026 personal, aurora tracker):** combines several signals into one composite Go/No-Go answer ("Should I go outside tonight?"), showing correlations instead of raw feeds.
- **Jackson Sweeney (2026 professional, Firefly Blue Ghost):** hundreds of telemetry points as decision support, with thermal health and risk status up front.
- **Christopher Field (2024 professional, steel alloys):** custom interactive panels for the specific scenario; his advice is not to build one dashboard to rule them all.

What we borrow:

1. **One question per dashboard.** Roster = "how is my roster doing and who should I look at?"; Character = "how has this character progressed and where are they stuck?"; Host = "is the data fresh and is the host healthy?"
2. **Answer before data.** Every dashboard opens with a hero row of stats/status; charts come next; streams and tables come last.
3. **Navigational springboard.** The Roster home links to Character journey (row click / data link passes `var-character`) and Host & history (freshness stat link). Every dashboard has header links back to the other two.
4. **Domain-shaped layout.** Characters grouped by faction/status, class colours used only where they carry meaning; status by text + colour, never colour alone.
5. **Context next to values.** Units in titles/legends, fixed axes (level 1-60, skill 0-300), thresholds on goal % and snapshot age, "last value" in legends, recent snapshot list beside the numbers.
6. **Interaction.** `character` variable (multi + All, default All), Roster filters for faction and status, shared time presets (7d / 30d / 90d / 1y), step-after lines for sparse hourly/12-hourly data.
7. **Core panels only.** Stat, timeseries, bar gauge, table, logs, state-timeline. No third-party plugin: it keeps manual import and MCP push simple and avoids the plugin signing/maintenance path.

### Dashboard 1 - Roster (home, UID `supple-companion-roster`)

Purpose: the entry point. Answers "how is my roster doing and who should I look at next?"

```text
[ Roster created/planned ] [ Highest level ] [ Avg checklist % ] [ Data fresh: 12m ago -> Host ]
[ Roster growth (created vs planned)   ][ Roster levels (bar gauge, created) ][ By faction ]
[ Characters table: name(link) | level+sparkline | class | faction | status | checklist % | gold ]
[ Recent snapshots (Loki, last 7 days)                                    ]
```

- Hero stats: created/planned counts; highest created level; average checklist completion across created characters; snapshot age with green/amber/red thresholds and a data link to Host & history.
- Roster growth: `sum by (status) (supple_roster_characters)` step lines (history starts when v0.3.0 begins exporting).
- Roster levels: horizontal bar gauge of `max by (character) (supple_character_level)`, max 60; profession/checklist bars optional on a second tab.
- Roster by faction: `sum by (faction) (supple_roster_characters_by_faction)`.
- Characters table: instant queries merged on `character` - level (with sparkline), class, faction, status, checklist %, gold. Character cell data-links to `d/supple-companion-character?var-character=${__value.raw}`.
- Recent snapshots: Loki snapshot records for the last 7 days (hidden when `logsEnabled` is false).

### Dashboard 2 - Character journey (UID `supple-companion-character`)

Purpose: drill-down for one character (or compare a few). Answers "how has this character progressed and where are they stuck?"

- Variable `character`: `label_values(supple_character_level, character)`, multi + All, default All. Only created characters have progression series; planned characters live on the Roster table.
- Hero stats: current level (+ change over the range), talent points spent / available, checklist completion %, gold.
- Level progression: `max by (character) (supple_character_level)` step-after line, fixed 1-60 axis, threshold at 60.
- Profession skills: `max by (character, profession) (supple_character_profession_skill)` step lines, fixed 0-300 axis, legend table with last value.
- Talents: spent, available and planned over time; "points left to spend" = available - spent in the stat.
- Goals and economy: checklist % (`100 * done / total`), crafting % when present, gold (`currency_copper / 10000`).

### Dashboard 3 - Host & history (UID `supple-companion-host`)

Purpose: ops and trust in the data. Answers "is the data fresh and is the host healthy?"

- Hero: **snapshot age** (`time() - max(supple_history_last_snapshot_timestamp_seconds)`) with thresholds green <12h, amber 12-14h, red >14h; snapshots stored; store revision; snapshots in the last 24h (Loki, when logs on).
- Snapshot age over time with 12h and 14h threshold lines; store revision step line showing write activity.
- Snapshots per day bar chart from Loki (`count_over_time` over snapshot records) to make the hourly-on-change + 12h heartbeat cadence visible.
- Snapshot records (Loki, parsed JSON: capturedAt, reason, changed, revision, characters) and host events (`event != "snapshot"`, errors stand out).
- Logger panels are marked optional in the JSON build notes so a metrics-only deployment can drop the Loki row without breaking the dashboard.

### Visual conventions

- 24-column grid; row heights: hero stats 4, charts 8, tables/logs 9-10. At most about 10-12 panels per dashboard.
- Faction colours: Alliance blue, Horde red, Skyborne violet; class colours only where meaningful; status always text + colour.
- Sparse data: step-after interpolation, points shown only on short ranges (auto radius), no fake zeroes for planned characters.
- Titles state the question/unit ("Level", "Profession skill (0-300)", "Checklist completion %"), never raw metric names.
- Prometheus series begin at the first v0.3.0 export. Older snapshots exist only in local history / Loki records (if backfilled), which is noted in the dashboards' empty-state notes.

### What we deliberately avoid

- One mega-dashboard, or a wall of raw metric feeds without a question.
- Per-talent or per-checklist-item series (cardinality); the logs already hold snapshot detail.
- Custom/third-party plugins for the first version (maintenance, signing, MCP/import friction).
- Decorative pie charts and colour-only meanings; thresholds and units stay consistent across the three dashboards.

## 6. Files touched

- `src/main.rs` - config sections with defaults, history routes, start worker in `serve()`, CLI commands, `init` generates `historyToken`.
- `src/history.rs`, `src/telemetry.rs` - new.
- `src/lib.rs` (or keep modules under `main.rs` with `mod`) - only if tests need shared access; decide during implementation.
- `Cargo.toml` / `Cargo.lock` - new dependencies, version 0.3.0.
- `Host_Checker.ps1` - history dir/latest snapshot age, history route check, OTLP config presence; `-TestOtlp` runs `otlp-test` and prints per-signal status.
- `installer/installer.nsi` - `APP_VERSION 0.3.0`, custom **Grafana Cloud (optional)** page (nsDialogs: checkbox, endpoint, instance ID, masked token, Test connection), calls `otlp-check` before `init`, failure dialog with Retry / Continue anyway / Skip Grafana, keeps existing OTLP config on upgrade, finish-page status line, `icacls` hardening for `config.json` and `connection.txt`.
- `installer/README` or guide section - what the installer page asks for and what the result means.
- `README.md` - config, history routes, Infinity recipe, link to `observability/README.md` (full Grafana Cloud guide), privacy note.
- `docs/grafana-cloud-setup.md` - source for the shipped `observability/README.md`, including Part D (Grafana MCP setup and bootstrap checklist); keep UI paths in sync with Grafana Cloud docs.

## 7. Tests

- Rust unit tests with an injectable clock: snapshot derivation for created/planned characters, all fields, missing/legacy shapes, currency, craftsmanship, legacy talents; cadence rules (change within the hour skipped, change after the hour captured, 12h heartbeat without change, startup catch-up, manual); monthly file partitioning and atomic rewrite; index contents; history routes return 401 without token, accept read token, reject read token on PUT.
- OTLP integration test against a local axum mock: assert paths `/v1/metrics` and `/v1/logs`, Basic auth header, non-empty protobuf body; exporter unreachable does not change store response; `otlp-test` and `otlp-check` exit code and classified message on success, 401, 403, 404, 500, TLS/DNS failure; `init` without OTLP flags preserves an existing `otlp` section; `init` with OTLP flags writes the section and never logs the token.
- Existing tests and CI stay green; no network access in tests.
- Manual, temp `SUPPLE_HOST_DIR`, `console`, PUT changes, inspect history files and routes; `otlp-test` against the real stack; verify metrics and logs in Grafana Explore; import dashboards.
- Manual installer matrix (VM or disposable host): fresh install skipping Grafana; fresh install with valid endpoint/token (test OK, finish status connected, service exports); bad token (401 + Continue anyway / Skip); missing scope (403); wrong endpoint (404); offline host (timeout, install still completes); upgrade over existing v0.2.3 / v0.3.0 config (OTLP settings kept, token not printed, config ACLs applied).

## 8. Phases

1. History: config, snapshot model, capture worker, monthly files, routes, `snapshot` CLI, tests, README.
2. OTLP: metrics/logs, config, `otlp-check` / `otlp-test` (with token via stdin/env), mock-server tests, dashboards and observability README.
3. Installer and diagnostics: Grafana Cloud installer page + connection check + finish status, `init` OTLP flags and config preservation, `icacls` hardening, Host_Checker `-TestOtlp`.
4. Optional: `backfill-otlp`, reachable-history path for Infinity in Grafana Cloud (tunnel or sync).

Phases 1-3 ship as Host v0.3.0 (installer, tag, GitHub release, README, Host_Checker). If phase 1 should be deployed sooner, tag Host v0.3.0 after phase 1 and v0.4.0 for the rest.

## 9. Acceptance criteria

- Store `PUT`/import behaviour and latency unchanged; existing config files work without edits.
- Snapshots occur at the agreed cadence, verified by tests and by inspecting files.
- History routes are token-protected; the read-only token cannot write.
- `otlp-test` succeeds against the stack and metrics/logs appear in Grafana; all three dashboards import and render, with working navigation between them.
- Metrics-only mode (`logsEnabled: false`) still renders every Prometheus panel and the alert rule; Loki panels are hidden.
- A disabled or unreachable OTLP endpoint never affects store requests.
- The installer checks the Grafana connection before writing OTLP config when the user opts in: a valid endpoint/token passes and the service exports; 401/403/404/offline produce a clear message and the install can still finish without Grafana.
- Upgrading an existing install never loses OTLP/history settings and never prints tokens.
- Installer builds and tags as Host v0.3.0; CI green.

## 10. Open items

- Grafana Cloud stack: OTLP endpoint URL, instance ID and access policy token (`metrics:write`, `logs:write`) to configure on the host. The token can be entered directly into `config.json` on the host rather than shared in chat.
- Dashboard datasource selection: template variable (planned) or fixed names after import.
- Whether `backfill-otlp` is wanted in the first OTLP release or later.
- Heartbeat timing: relative to the last capture (planned) or fixed 00:00 / 12:00 UTC.
